//! Recursive tree copy keeping modes and mtimes, and a `(size, mtime)` manifest of a tree. Port of
//! the MIT oh-my-pi `pi-iso` `tree.rs` (`copy_dir_contents`, `copy_symlink`, `remove_existing`)
//! and the `Rcopy` per-entry actions of `rcopy.rs`; the manifest is NEW (plain-mode change
//! detection, spec §4).
use std::collections::BTreeMap;
use std::fs::{self, FileType};
use std::io;
use std::path::{Path, PathBuf};

/// Removes the tree, file or symlink at `path`; a missing path is fine.
///
/// # Errors
/// Removal failed.
pub fn remove_existing(path: &Path) -> io::Result<()> {
    let result = match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
        Ok(meta) if is_dir_link(meta.file_type()) => maho_support::remove_dir_link(path),
        Ok(_) => fs::remove_file(path),
        Err(error) => Err(error),
    };
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// The tree being copied and its copy.
#[derive(Clone, Copy, Debug)]
pub struct Roots<'a> {
    pub from: &'a Path,
    pub to: &'a Path,
}

impl Roots<'_> {
    /// The place in the copy that stands for what the link `src` leads to; `None` when that is
    /// outside the copied tree or does not exist.
    fn rebased_target(self, src: &Path) -> Option<PathBuf> {
        let led = fs::canonicalize(src).ok()?;
        let inside = led.strip_prefix(fs::canonicalize(self.from).ok()?).ok()?;
        Some(self.to.join(inside))
    }
}

/// Whether `link` is a directory link of Windows: a directory symlink or a junction, which are
/// removed and made as directories. Unix has one kind of link.
fn is_dir_link(link: FileType) -> bool {
    #[cfg(windows)]
    {
        std::os::windows::fs::FileTypeExt::is_symlink_dir(&link)
    }
    #[cfg(not(windows))]
    {
        let _ = link;
        false
    }
}

/// The junctions under `root`, relative to it with `/`. Git takes a junction for a directory and
/// would record, as part of the project, the files it leads to. Only Windows has them.
///
/// # Errors
/// A directory or link could not be read.
pub fn junctions(root: &Path) -> io::Result<Vec<String>> {
    #[cfg(windows)]
    {
        let mut found = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir)? {
                let entry = entry?;
                let kind = entry.file_type()?;
                let path = entry.path();
                if kind.is_dir() {
                    stack.push(path);
                } else if is_dir_link(kind)
                    && is_junction(&path)?
                    && let Ok(rel) = path.strip_prefix(root)
                {
                    found.push(rel_string(rel));
                }
            }
        }
        Ok(found)
    }
    #[cfg(not(windows))]
    {
        let _ = root;
        Ok(Vec::new())
    }
}

/// Whether the directory link `link` is a junction and not a symlink; std tells no difference.
#[cfg(windows)]
#[allow(unsafe_code)]
fn is_junction(link: &Path) -> io::Result<bool> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_READ_ATTRIBUTES, FileAttributeTagInfo, GetFileInformationByHandleEx,
    };
    /// winnt.h.
    const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
    let file = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(link)?;
    let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
    // SAFETY: `file` is open for the whole call, and `info` is a live, writable struct of the
    // type and size that this information class fills.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileAttributeTagInfo,
            (&raw mut info).cast(),
            std::mem::size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info.ReparseTag == IO_REPARSE_TAG_MOUNT_POINT)
}

fn create_symlink(target: &Path, link: &Path, dir: bool) -> io::Result<()> {
    #[cfg(windows)]
    {
        if dir {
            std::os::windows::fs::symlink_dir(target, link)
        } else {
            std::os::windows::fs::symlink_file(target, link)
        }
    }
    #[cfg(not(windows))]
    {
        let _ = dir;
        std::os::unix::fs::symlink(target, link)
    }
}

/// Recreates the symlink `src` at `dst` with the same target; `file_type` is `src`'s own
/// (unfollowed) type.
///
/// Windows makes symlinks only in Developer Mode or for administrators. Without that right a
/// directory link becomes a junction, a file link a copy of the file, and a link that leads nowhere
/// is left out. A junction holds an absolute target, so on Windows an absolute directory link into
/// the copied tree leads into the copy instead: the original must not be written through it.
///
/// # Errors
/// Reading or creating the link failed.
pub fn copy_symlink(
    src: &Path,
    dst: &Path,
    file_type: FileType,
    roots: Roots<'_>,
) -> io::Result<()> {
    copy_symlink_with(src, dst, file_type, roots, create_symlink)
}

fn copy_symlink_with(
    src: &Path,
    dst: &Path,
    file_type: FileType,
    roots: Roots<'_>,
    create: impl FnOnce(&Path, &Path, bool) -> io::Result<()>,
) -> io::Result<()> {
    /// winerror.h: "A required privilege is not held by the client."
    const ERROR_PRIVILEGE_NOT_HELD: i32 = 1314;
    let dir = is_dir_link(file_type);
    let mut target = fs::read_link(src)?;
    if dir
        && target.is_absolute()
        && let Some(rebased) = roots.rebased_target(src)
    {
        target = rebased;
    }
    match create(&target, dst, dir) {
        Err(error) if error.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD) => {
            copy_link_without_symlink(src, dst, roots)
        }
        result => result,
    }
}

/// What stands for the link `src` where symlinks cannot be made.
fn copy_link_without_symlink(src: &Path, dst: &Path, roots: Roots<'_>) -> io::Result<()> {
    let Ok(meta) = fs::metadata(src) else {
        maho_support::log(
            &format!(
                "The symbolic link {} leads nowhere and was not copied.",
                src.display()
            ),
            None,
        );
        return Ok(());
    };
    if meta.is_file() {
        return copy_file(src, dst);
    }
    if !meta.is_dir() {
        return Ok(());
    }
    let target = match roots.rebased_target(src) {
        Some(target) => target,
        None => fs::canonicalize(src)?,
    };
    maho_support::create_dir_link(&target, dst).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "Could not copy the symbolic link {}: Windows needs Developer Mode or administrator rights to create links ({error})",
                src.display()
            ),
        )
    })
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
/// belong to a running process and are left out, as in [`copy_dir_contents`]. `roots` are the trees
/// that `src` and `dst` belong to.
///
/// # Errors
/// Any entry could not be copied.
pub fn copy_path(src: &Path, dst: &Path, roots: Roots<'_>) -> io::Result<()> {
    let meta = fs::symlink_metadata(src)?;
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    if meta.file_type().is_symlink() {
        remove_existing(dst)?;
        copy_symlink(src, dst, meta.file_type(), roots)
    } else if meta.is_dir() {
        fs::create_dir_all(dst)?;
        copy_entries(src, dst, &[], roots)?;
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
    copy_entries(src, dst, skip, Roots { from: src, to: dst })
}

fn copy_entries(src: &Path, dst: &Path, skip: &[&str], roots: Roots<'_>) -> io::Result<()> {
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
            copy_symlink(&from, &to, kind, roots)?;
        } else if kind.is_dir() {
            fs::create_dir_all(&to)?;
            copy_entries(&from, &to, &[], roots)?;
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

    /// Opening a fifo without a writer blocks for ever, so the copy runs beside a bounded wait.
    #[cfg(unix)]
    #[test]
    fn a_fifo_in_the_source_does_not_block_the_copy() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
        fs::create_dir(&src).expect("mkdir");
        fs::write(src.join("f.txt"), "x").expect("write");
        let made = std::process::Command::new("mkfifo")
            .arg(src.join("pipe"))
            .status()
            .expect("mkfifo");
        assert!(made.success());
        let (done, copied) = std::sync::mpsc::channel();
        let (from, to) = (src.clone(), dst.clone());
        std::thread::spawn(move || {
            let roots = Roots {
                from: &from,
                to: &to,
            };
            let tree = copy_path(&from, &to, roots);
            let alone = copy_path(&from.join("pipe"), &to.join("pipe"), roots);
            done.send((tree, alone)).expect("send");
        });
        let (tree, alone) = copied
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the copy ends");
        tree.expect("copy the tree");
        alone.expect("copy the fifo");
        assert!(dst.join("f.txt").is_file());
        assert!(fs::symlink_metadata(dst.join("pipe")).is_err());
    }

    /// The Windows answer without Developer Mode, given by a stand-in for the system call.
    #[cfg(unix)]
    #[test]
    fn links_are_replaced_when_symlinks_are_not_allowed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
        let outside = dir.path().join("outside");
        for made in [&src.join("real"), &dst.join("real"), &outside] {
            fs::create_dir_all(made).expect("mkdir");
        }
        fs::write(src.join("real/f.txt"), "original").expect("write");
        let copy = |name: &str, target: &Path, code: i32| {
            let link = src.join(name);
            std::os::unix::fs::symlink(target, &link).expect("symlink");
            let file_type = fs::symlink_metadata(&link).expect("link").file_type();
            let roots = Roots {
                from: &src,
                to: &dst,
            };
            copy_symlink_with(&link, &dst.join(name), file_type, roots, |_, _, _| {
                Err(io::Error::from_raw_os_error(code))
            })
        };
        copy("relative", Path::new("real"), 1314).expect("relative");
        copy("absolute", &src.join("real"), 1314).expect("absolute");
        copy("away", Path::new("../outside"), 1314).expect("away");
        copy("file", Path::new("real/f.txt"), 1314).expect("file");
        copy("broken", Path::new("missing"), 1314).expect("broken");
        let other = copy("other", Path::new("real"), 5).expect_err("another error");
        assert_eq!(other.raw_os_error(), Some(5));

        for name in ["relative", "absolute"] {
            assert_eq!(
                fs::read_link(dst.join(name)).expect("directory link"),
                dst.join("real")
            );
            fs::write(dst.join(name).join("f.txt"), "changed").expect("write through the link");
            assert_eq!(
                fs::read_to_string(src.join("real/f.txt")).expect("read"),
                "original"
            );
        }
        assert_eq!(
            fs::read_link(dst.join("away")).expect("directory link"),
            fs::canonicalize(&outside).expect("canonical")
        );
        let file = fs::symlink_metadata(dst.join("file")).expect("file");
        assert!(file.is_file());
        assert_eq!(
            fs::read_to_string(dst.join("file")).expect("read"),
            "original"
        );
        for name in ["broken", "other"] {
            assert!(fs::symlink_metadata(dst.join(name)).is_err(), "{name}");
        }
    }

    /// A pnpm tree is full of junctions with absolute targets; copying them needs no rights, and
    /// what is written through a copied one stays in the copy.
    #[cfg(windows)]
    #[test]
    fn a_copied_junction_leads_into_the_copy() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
        fs::create_dir_all(src.join("store")).expect("mkdir");
        fs::create_dir(&dst).expect("mkdir");
        fs::write(src.join("store/f.txt"), "original").expect("write");
        maho_support::create_dir_link(Path::new("store"), &src.join("link")).expect("junction");

        copy_dir_contents(&src, &dst, &[]).expect("copy");
        assert!(
            fs::symlink_metadata(dst.join("link"))
                .expect("link")
                .file_type()
                .is_symlink()
        );
        fs::write(dst.join("link/f.txt"), "changed").expect("write through the link");
        let read = |path: PathBuf| fs::read_to_string(path).expect("read");
        assert_eq!(read(dst.join("store/f.txt")), "changed");
        assert_eq!(read(src.join("store/f.txt")), "original");

        // Removing the link leaves what it leads to.
        remove_existing(&dst.join("link")).expect("remove");
        assert!(fs::symlink_metadata(dst.join("link")).is_err());
        assert_eq!(read(dst.join("store/f.txt")), "changed");
    }
}
