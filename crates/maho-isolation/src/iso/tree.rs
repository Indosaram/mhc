//! Helpers shared by the backends that materialize `merged` as a real
//! directory tree (rcopy, Linux reflink, Windows block clone) and by the
//! backends that validate a `lower` source directory.

use std::{
    ffi::OsStr,
    fs::{self, FileType},
    io,
    path::{Path, PathBuf},
};

use crate::iso::{IsoError, IsoResult};
use crate::tree::Roots;

/// Resolves `path` against the current directory, checks that it is a
/// directory, and canonicalizes it when possible. `what` names the source in
/// error messages; `make_err` picks the error class, since some backends
/// report a bad source as unavailable so the caller falls back.
pub fn canonical_existing_dir(
    path: &Path,
    what: &str,
    make_err: fn(String) -> IsoError,
) -> IsoResult<PathBuf> {
    let resolved = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let meta = fs::metadata(&resolved)
        .map_err(|err| make_err(format!("invalid {what} {}: {err}", resolved.display())))?;
    if !meta.is_dir() {
        return Err(make_err(format!(
            "{what} {} is not a directory",
            resolved.display()
        )));
    }
    Ok(fs::canonicalize(&resolved).unwrap_or(resolved))
}

/// Creates `merged`'s parent and clears whatever is at `merged` with `remove`,
/// so the walk starts from a fresh destination. `what` names the backend in
/// the error message.
pub fn prepare_destination(
    merged: &Path,
    what: &str,
    remove: impl FnOnce(&Path) -> io::Result<()>,
) -> IsoResult<()> {
    if let Some(parent) = merged.parent() {
        fs::create_dir_all(parent).map_err(|err| {
            IsoError::other(format!("create parent of {}: {err}", merged.display()))
        })?;
    }
    remove(merged).map_err(|err| {
        IsoError::other(format!(
            "unable to clear {} before {what}: {err}",
            merged.display()
        ))
    })
}

/// [`crate::tree::copy_symlink`] with this module's error type.
pub fn copy_symlink(
    src: &Path,
    dst: &Path,
    file_type: FileType,
    roots: Roots<'_>,
) -> IsoResult<()> {
    crate::tree::copy_symlink(src, dst, file_type, roots)
        .map_err(|err| IsoError::other(format!("symlink {}: {err}", dst.display())))
}

/// Per-entry actions of [`copy_dir_contents`].
pub trait TreeCopy {
    /// Recreates the symlink `src` at `dst`.
    fn symlink(&self, src: &Path, dst: &Path, file_type: FileType) -> IsoResult<()>;
    /// Copies the regular file `src` to `dst`.
    fn file(&self, src: &Path, dst: &Path) -> IsoResult<()>;
    /// Runs after the directory `dst` has been filled from `src`.
    fn finish_dir(&self, src: &Path, dst: &Path) -> IsoResult<()>;
}

/// Copies the entries of the directory `src` into the existing directory
/// `dst`, recursing into subdirectories. Top-level entries named in `skip` are
/// left out; the dispatch uses the directory listing's file types, so
/// symlinks are never followed. Sockets, fifos and devices are process-owned
/// ephemera and are left out.
pub fn copy_dir_contents(
    src: &Path,
    dst: &Path,
    skip: &[&OsStr],
    copy: &impl TreeCopy,
) -> IsoResult<()> {
    let entries = fs::read_dir(src)
        .map_err(|err| IsoError::other(format!("read_dir {}: {err}", src.display())))?;
    for entry in entries {
        let entry = entry
            .map_err(|err| IsoError::other(format!("dir entry in {}: {err}", src.display())))?;
        let name = entry.file_name();
        if skip.contains(&name.as_os_str()) {
            continue;
        }
        let src_path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|err| IsoError::other(format!("file_type {}: {err}", src_path.display())))?;
        let dst_path = dst.join(&name);
        if file_type.is_symlink() {
            copy.symlink(&src_path, &dst_path, file_type)?;
        } else if file_type.is_dir() {
            fs::create_dir_all(&dst_path)
                .map_err(|err| IsoError::other(format!("create {}: {err}", dst_path.display())))?;
            copy_dir_contents(&src_path, &dst_path, &[], copy)?;
            copy.finish_dir(&src_path, &dst_path)?;
        } else if file_type.is_file() {
            copy.file(&src_path, &dst_path)?;
        }
    }
    Ok(())
}
