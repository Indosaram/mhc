//! Recursive tree copy keeping modes and mtimes, and a `(size, mtime)` manifest of a tree. Port of
//! the MIT oh-my-pi `pi-iso` `tree.rs` (`copy_dir_contents`, `copy_symlink`, `remove_existing`)
//! and the `Rcopy` per-entry actions of `rcopy.rs`; the manifest is NEW (plain-mode change
//! detection, spec §4).
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Removes the tree, file or symlink at `path`; a missing path is fine.
///
/// # Errors
/// Removal failed.
pub fn remove_existing(path: &Path) -> io::Result<()> {
    let result = match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(error) => Err(error),
    };
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// Recreates the symlink `src` at `dst` with the same target.
///
/// # Errors
/// Reading or creating the link failed.
pub fn copy_symlink(src: &Path, dst: &Path) -> io::Result<()> {
    let target = fs::read_link(src)?;
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, dst)
    }
    #[cfg(windows)]
    {
        if fs::metadata(src).is_ok_and(|m| m.is_dir()) {
            std::os::windows::fs::symlink_dir(target, dst)
        } else {
            std::os::windows::fs::symlink_file(target, dst)
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target, dst);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "symlinks are not supported here",
        ))
    }
}

/// Mirrors `src`'s mtime onto `dst` (best effort; the mtime only speeds up change detection).
pub fn copy_mtime(src: &Path, dst: &Path) {
    let Ok(mtime) = fs::metadata(src).and_then(|meta| meta.modified()) else {
        return;
    };
    if let Ok(file) = open_for_times(dst) {
        let _ = file.set_modified(mtime);
    }
}

/// Opens `path` (file or directory) so its timestamps can be set. Unix sets times through any
/// descriptor the owner holds. Windows `SetFileTime` needs a handle with `FILE_WRITE_ATTRIBUTES`
/// (a plain `File::open` is read-only and fails with "Access is denied"), and a directory handle
/// needs `FILE_FLAG_BACKUP_SEMANTICS`.
///
/// # Errors
/// The path could not be opened.
pub fn open_for_times(path: &Path) -> io::Result<fs::File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // winnt.h FILE_WRITE_ATTRIBUTES; winbase.h FILE_FLAG_BACKUP_SEMANTICS.
        const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        fs::OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
    }
    #[cfg(not(windows))]
    {
        fs::File::open(path)
    }
}

/// Copies one regular file, keeping its mode (via `fs::copy`) and mtime.
///
/// # Errors
/// The copy failed.
pub fn copy_file(src: &Path, dst: &Path) -> io::Result<()> {
    fs::copy(src, dst)?;
    copy_mtime(src, dst);
    Ok(())
}

/// Copies one path (file, symlink, directory tree) from `src` to `dst`. Sockets, fifos and devices
/// belong to a running process and are left out, as in [`copy_dir_contents`].
///
/// # Errors
/// Any entry could not be copied.
pub fn copy_path(src: &Path, dst: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(src)?;
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    if meta.file_type().is_symlink() {
        remove_existing(dst)?;
        copy_symlink(src, dst)
    } else if meta.is_dir() {
        fs::create_dir_all(dst)?;
        copy_dir_contents(src, dst, &[])?;
        copy_mtime(src, dst);
        Ok(())
    } else if meta.is_file() {
        copy_file(src, dst)
    } else {
        Ok(())
    }
}

/// Copies the entries of `src` into the existing directory `dst`, recursing; top-level names in
/// `skip` are left out and symlinks are recreated, never followed. Sockets, fifos and devices are
/// left out: opening one fails or blocks.
///
/// # Errors
/// Any entry could not be copied.
pub fn copy_dir_contents(src: &Path, dst: &Path, skip: &[&str]) -> io::Result<()> {
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_str().is_some_and(|name| skip.contains(&name)) {
            continue;
        }
        let from = entry.path();
        let to = dst.join(&name);
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            copy_symlink(&from, &to)?;
        } else if kind.is_dir() {
            fs::create_dir_all(&to)?;
            copy_dir_contents(&from, &to, &[])?;
            copy_mtime(&from, &to);
        } else if kind.is_file() {
            copy_file(&from, &to)?;
        }
    }
    Ok(())
}

/// Whether `dir` is a Cargo target directory (tagged when Cargo created it) or a profile directory
/// in one that existed before (it holds the fingerprints).
fn is_cargo_output(dir: &Path) -> bool {
    dir.join(".fingerprint").is_dir()
        || fs::read_to_string(dir.join("CACHEDIR.TAG"))
            .is_ok_and(|tag| tag.contains("created by cargo"))
}

/// Makes Cargo rebuild the crates of a tree copied with its `target` directory: gives every `.rs`
/// file under `root` the current time. Cargo would otherwise take the copied build output as fresh,
/// although it was compiled with the original's absolute paths (`env!("CARGO_MANIFEST_DIR")`), and a
/// test run in the copy would read and write the original. Dependencies from a registry stay fresh.
/// Returns whether anything was touched; a tree without a Cargo target directory is left alone.
///
/// # Errors
/// A directory could not be read or a file's time could not be set.
pub fn refresh_cargo_sources(root: &Path) -> io::Result<bool> {
    let mut has_target = false;
    let mut sources = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if is_cargo_output(&dir) {
            has_target = true;
            continue;
        }
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let path = entry.path();
            if kind.is_dir() {
                if entry.file_name() != ".git" {
                    stack.push(path);
                }
            } else if kind.is_file() && path.extension().is_some_and(|ext| ext == "rs") {
                sources.push(path);
            }
        }
    }
    if !has_target {
        return Ok(false);
    }
    let now = std::time::SystemTime::now();
    for path in &sources {
        open_for_times(path)?.set_modified(now)?;
    }
    Ok(!sources.is_empty())
}

/// Size and modification time of one entry of a manifest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntryMeta {
    pub len: u64,
    pub mtime_ns: u128,
    pub symlink: bool,
}

impl EntryMeta {
    /// The entry at `path` (not following symlinks); `None` when absent or a directory.
    pub fn of(path: &Path) -> Option<Self> {
        let meta = fs::symlink_metadata(path).ok()?;
        if meta.is_dir() {
            return None;
        }
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        Some(Self {
            len: meta.len(),
            mtime_ns,
            symlink: meta.file_type().is_symlink(),
        })
    }
}

/// Relative path (with `/`) → meta of every file and symlink under `root`.
pub type Manifest = BTreeMap<String, EntryMeta>;

/// Walks `root` (symlinks not followed).
///
/// # Errors
/// A directory could not be read.
pub fn manifest(root: &Path) -> io::Result<Manifest> {
    let mut out = Manifest::new();
    let mut stack: Vec<PathBuf> = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            let kind = entry.file_type()?;
            if kind.is_dir() {
                stack.push(path);
                continue;
            }
            if !kind.is_file() && !kind.is_symlink() {
                continue;
            }
            if let (Some(meta), Ok(rel)) = (EntryMeta::of(&path), path.strip_prefix(root)) {
                out.insert(rel_string(rel), meta);
            }
        }
    }
    Ok(out)
}

/// `rel` with `/` separators.
pub fn rel_string(rel: &Path) -> String {
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_keeps_mtimes_symlinks_and_skips() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src = dir.path().join("src");
        fs::create_dir_all(src.join("sub")).expect("mkdir");
        fs::write(src.join("sub/f.txt"), "x").expect("write");
        fs::write(src.join("skip.me"), "x").expect("write");
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        open_for_times(&src.join("sub/f.txt"))
            .and_then(|f| f.set_modified(old))
            .expect("mtime");
        #[cfg(unix)]
        std::os::unix::fs::symlink("sub/f.txt", src.join("link")).expect("symlink");
        let dst = dir.path().join("dst");
        fs::create_dir_all(&dst).expect("mkdir");
        copy_dir_contents(&src, &dst, &["skip.me"]).expect("copy");
        assert!(!dst.join("skip.me").exists());
        assert_eq!(
            fs::metadata(dst.join("sub/f.txt"))
                .and_then(|m| m.modified())
                .expect("mtime"),
            old
        );
        #[cfg(unix)]
        assert!(
            fs::symlink_metadata(dst.join("link"))
                .expect("link")
                .file_type()
                .is_symlink()
        );
        let a = manifest(&src).expect("manifest");
        let b = manifest(&dst).expect("manifest");
        assert_eq!(a.get("sub/f.txt"), b.get("sub/f.txt"));
        assert!(b.contains_key("sub/f.txt") && !b.contains_key("skip.me"));
    }
}
