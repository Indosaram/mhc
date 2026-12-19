//! The loop advertises `.omo/evidence` as the place for QA artifacts, which land in the user's own
//! repository and can grow to gigabytes of screenshots and logs (omo #10799, #14750). A
//! self-ignoring `.gitignore` inside that directory keeps untracked artifacts out of `git status`
//! without touching the repository's own ignore rules or anything else under `.omo/` the user may
//! track. An existing `.gitignore` is left byte for byte, and a non-directory (or symlink) at
//! `.omo` or `.omo/evidence` is never written through.

use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::Path;

/// Creates `.omo/evidence/.gitignore` (`*`) under `repo_root` when it does not exist yet.
pub fn ensure_evidence_ignored(repo_root: &Path) -> io::Result<()> {
    let workspace = repo_root.join(".omo");
    let root = workspace.join("evidence");
    if !fs::symlink_metadata(&workspace)?.is_dir() {
        return Err(io::Error::other(".omo is not a real directory"));
    }
    match fs::create_dir(&root) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    if !fs::symlink_metadata(&root)?.is_dir() {
        return Err(io::Error::other(".omo/evidence is not a real directory"));
    }
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(root.join(".gitignore"))
    {
        Ok(mut file) => file.write_all(b"*\n"),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

/// [`ensure_evidence_ignored`] after a state write: a failure never fails the write, it is
/// reported on stderr.
pub(crate) fn ensure_evidence_ignored_or_warn(repo_root: &Path) {
    if let Err(error) = ensure_evidence_ignored(repo_root) {
        eprintln!("[ulw-loop] could not set up .omo/evidence/.gitignore: {error}");
    }
}
