//! One directory entry held by a second name, so that a check and a removal mean the same file.
//!
//! A file system may give a new file the inode number of a deleted one, and on XFS the change time too when both happen
//! within one clock tick. So equal numbers prove "still the same entry" only while something keeps the first inode
//! alive. The hard link made here does that.

use std::fs::Metadata;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// The name of the link in the private folder: the one a socket's bind folder uses, so whoever reclaims those reclaims
/// a pin that a killed process left.
const PIN: &str = "s";
const ASIDE: &str = "aside";

/// What the name of a [`PinnedEntry`] refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinnedEntryState {
    Pinned,
    Gone,
    Replaced,
}

/// The entry that was at `path` when it was pinned. Dropping it removes the private folder, never the entry.
#[derive(Debug, PartialEq, Eq)]
pub struct PinnedEntry {
    path: PathBuf,
    dir: PathBuf,
    keep_dir: bool,
}

impl PinnedEntry {
    /// Pins the entry at `path`; `None` when there is none. Takes over `dir`, an empty private folder on the same file
    /// system. A symlink is pinned itself, not its target; a directory cannot be pinned.
    pub fn new(path: &Path, dir: PathBuf) -> io::Result<Option<Self>> {
        let pinned = Self {
            path: path.to_owned(),
            dir,
            keep_dir: false,
        };
        match std::fs::hard_link(path, pinned.dir.join(PIN)) {
            Ok(()) => Ok(Some(pinned)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(io::Error::new(
                error.kind(),
                format!("{}: cannot be held for a check: {error}", path.display()),
            )),
        }
    }

    /// The pinned entry's own metadata, whatever its name refers to by now.
    pub fn metadata(&self) -> io::Result<Metadata> {
        std::fs::symlink_metadata(self.dir.join(PIN))
    }

    pub fn state(&self) -> io::Result<PinnedEntryState> {
        match std::fs::symlink_metadata(&self.path) {
            Ok(current) => Ok(self.compare(&current)?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(PinnedEntryState::Gone),
            Err(error) => Err(error),
        }
    }

    /// Removes the pinned entry's name and answers what was there. The entry is moved aside and looked at before it is
    /// deleted, so one that took the name since the last check is put back instead.
    pub fn remove(mut self) -> io::Result<PinnedEntryState> {
        let aside = self.dir.join(ASIDE);
        match std::fs::rename(&self.path, &aside) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(PinnedEntryState::Gone);
            }
            Err(error) => return Err(error),
        }
        let moved = std::fs::symlink_metadata(&aside).and_then(|moved| self.compare(&moved));
        if matches!(moved, Ok(PinnedEntryState::Pinned)) {
            return Ok(PinnedEntryState::Pinned);
        }
        if let Err(error) = put_back(&aside, &self.path) {
            self.keep_dir = true;
            return Err(io::Error::new(
                error.kind(),
                format!(
                    "{}: replaced during its removal; the new entry is at {}: {error}",
                    self.path.display(),
                    aside.display()
                ),
            ));
        }
        moved
    }

    fn compare(&self, entry: &Metadata) -> io::Result<PinnedEntryState> {
        let pinned = self.metadata()?;
        Ok(
            if (pinned.dev(), pinned.ino()) == (entry.dev(), entry.ino()) {
                PinnedEntryState::Pinned
            } else {
                PinnedEntryState::Replaced
            },
        )
    }
}

impl Drop for PinnedEntry {
    fn drop(&mut self) {
        if !self.keep_dir {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

/// Gives `aside` its name back, unless a still newer entry has it: a link, unlike a rename, never overwrites.
fn put_back(aside: &Path, path: &Path) -> io::Result<()> {
    match std::fs::hard_link(aside, path) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => Err(error),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::{UnixListener, UnixStream};

    fn pin(root: &Path, path: &Path) -> Option<PinnedEntry> {
        let dir = root.join("pin");
        std::fs::create_dir(&dir).expect("mkdir");
        PinnedEntry::new(path, dir).expect("pin")
    }

    #[test]
    fn a_listener_that_took_the_name_is_told_apart_and_survives_the_removal() {
        let root = tempfile::tempdir().expect("tempdir");
        let path = root.path().join("s.sock");
        drop(UnixListener::bind(&path).expect("stale"));
        let pinned = pin(root.path(), &path).expect("present");
        assert_eq!(pinned.state().expect("state"), PinnedEntryState::Pinned);
        std::fs::remove_file(&path).expect("unlink");
        assert_eq!(pinned.state().expect("state"), PinnedEntryState::Gone);
        let _listener = UnixListener::bind(&path).expect("rebind");
        assert_eq!(pinned.state().expect("state"), PinnedEntryState::Replaced);
        // As if it had bound right after the last check.
        assert_eq!(pinned.remove().expect("remove"), PinnedEntryState::Replaced);
        UnixStream::connect(&path).expect("still served");
        assert_eq!(std::fs::read_dir(root.path()).expect("list").count(), 1);
    }

    #[test]
    fn the_pinned_entry_is_removed_and_a_missing_one_is_no_error() {
        let root = tempfile::tempdir().expect("tempdir");
        let path = root.path().join("s.sock");
        assert_eq!(pin(root.path(), &path), None);
        drop(UnixListener::bind(&path).expect("stale"));
        let pinned = pin(root.path(), &path).expect("present");
        assert_eq!(pinned.remove().expect("remove"), PinnedEntryState::Pinned);
        drop(UnixListener::bind(&path).expect("stale"));
        let pinned = pin(root.path(), &path).expect("present");
        std::fs::remove_file(&path).expect("unlink");
        assert_eq!(pinned.remove().expect("remove"), PinnedEntryState::Gone);
        assert_eq!(std::fs::read_dir(root.path()).expect("list").count(), 0);
    }

    #[test]
    fn putting_an_entry_back_never_overwrites_a_newer_one() {
        let root = tempfile::tempdir().expect("tempdir");
        let (aside, path) = (root.path().join("aside"), root.path().join("name"));
        std::fs::write(&aside, "older").expect("write");
        std::fs::write(&path, "newest").expect("write");
        put_back(&aside, &path).expect("kept");
        assert_eq!(std::fs::read(&path).expect("read"), b"newest");
        std::fs::remove_file(&path).expect("unlink");
        put_back(&aside, &path).expect("restored");
        assert_eq!(std::fs::read(&path).expect("read"), b"older");
    }
}
