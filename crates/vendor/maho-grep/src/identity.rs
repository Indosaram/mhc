//! Which file is which, whatever its name (senpi#7528): the protected identity files a search must neither walk into
//! nor read, and the hard links to them. Every check of whether one file is another goes through this module, so how
//! the platform tells files apart is written once.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

// What a file is, whatever its name: device and inode on Unix, the handle's volume serial number and file index
// (through `same_file`, as std reports neither on stable) on Windows, nothing where neither is available.
#[cfg(unix)]
type Object = (u64, u64);

/// A file's handle, with the size the file had when it was opened: a hard link is the same size, which spares the open
/// of every candidate of another size.
#[cfg(windows)]
struct Object {
    handle: same_file::Handle,
    len: u64,
}

// Two objects are one file when their handles are, whatever size each was opened at.
#[cfg(windows)]
impl PartialEq for Object {
    fn eq(&self, other: &Self) -> bool {
        self.handle == other.handle
    }
}

#[cfg(not(any(unix, windows)))]
type Object = std::convert::Infallible;

#[cfg(unix)]
fn object_of_metadata(info: &fs::Metadata) -> Object {
    use std::os::unix::fs::MetadataExt;
    (info.dev(), info.ino())
}

/// The object `path` names. `info` is its metadata when the caller has it, which spares Unix the stat; Windows opens
/// the path either way, with no access rights requested, so a file another process holds open cannot refuse the open.
fn object_at(path: &Path, info: Option<&fs::Metadata>) -> io::Result<Object> {
    #[cfg(unix)]
    {
        match info {
            Some(info) => Ok(object_of_metadata(info)),
            None => fs::metadata(path).map(|info| object_of_metadata(&info)),
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let file = fs::OpenOptions::new().access_mode(0).open(path)?;
        let len = match info {
            Some(info) => info.len(),
            None => file.metadata()?.len(),
        };
        Ok(Object {
            handle: same_file::Handle::from_file(file)?,
            len,
        })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, info);
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// The object an open descriptor names; `info` is its `fstat`.
fn object_of_open_file(file: &fs::File, info: &fs::Metadata) -> io::Result<Object> {
    #[cfg(unix)]
    {
        let _ = file;
        Ok(object_of_metadata(info))
    }
    #[cfg(windows)]
    {
        Ok(Object {
            handle: same_file::Handle::from_file(file.try_clone()?)?,
            len: info.len(),
        })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (file, info);
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// Whether a file with metadata `info` can be a hard link to a file that was `len` long: only a regular file of that
/// size can, which spares the open of every other candidate.
#[cfg(windows)]
fn can_link(info: &fs::Metadata, len: u64) -> bool {
    info.is_file() && info.len() == len
}

struct Identity {
    path: PathBuf,
    object: Option<Object>,
}

/// The protected identity files of one search, resolved once: each by name and by the object it names, so a candidate
/// is compared with them without a stat per identity (senpi#7528).
pub struct Identities(Vec<Identity>);

impl Identities {
    /// An identity that is not there, as most identity names are not, is told by its name alone.
    pub fn new<P: AsRef<Path>>(paths: &[P]) -> Self {
        Self(
            paths
                .iter()
                .map(|path| Identity {
                    path: path.as_ref().to_path_buf(),
                    object: object_at(path.as_ref(), None).ok(),
                })
                .collect(),
        )
    }

    /// The identity files, as named.
    pub fn paths(&self) -> impl Iterator<Item = &Path> {
        self.0.iter().map(|identity| identity.path.as_path())
    }

    /// Whether `path` (canonical) is an identity file, by name or, on Unix, by device and inode. Windows compares
    /// the object only at open: telling aliases apart there costs an open per candidate.
    pub(crate) fn is_identity(&self, path: &Path) -> bool {
        if self.is_named(path) {
            return true;
        }
        #[cfg(unix)]
        {
            // With no identity on disk there is nothing to compare with, so no stat per candidate either.
            self.has_objects() && object_at(path, None).is_ok_and(|object| self.named_by(&object).is_some())
        }
        #[cfg(not(unix))]
        false
    }

    /// The identity file an open descriptor is, if any; `info` is its `fstat`. A candidate can become one after the
    /// walk (a hard link swapped in), so the descriptor that will be read is the one checked. With no identity on disk
    /// there is nothing to compare with, so the descriptor is not probed: an unguarded search pays nothing per file.
    pub(crate) fn of_open_file(&self, file: &fs::File, info: &fs::Metadata) -> io::Result<Option<&Path>> {
        if !self.has_objects() {
            return Ok(None);
        }
        Ok(self.named_by(&object_of_open_file(file, info)?))
    }

    /// Whether `path` (canonical), whose metadata is `info`, is an identity file, by name or by the object it names (a
    /// hard link need not resemble the identity): its device and inode on Unix, the handle it opens to on Windows.
    /// Unix does no I/O; Windows opens only a candidate of an identity's size, and fails with the open's error.
    pub fn hides(&self, path: &Path, info: &fs::Metadata) -> io::Result<bool> {
        if self.is_named(path) {
            return Ok(true);
        }
        if !self.has_objects() {
            return Ok(false);
        }
        #[cfg(windows)]
        {
            let sized = self
                .0
                .iter()
                .filter_map(|identity| identity.object.as_ref())
                .any(|object| can_link(info, object.len));
            if !sized {
                return Ok(false);
            }
        }
        Ok(self.named_by(&object_at(path, Some(info))?).is_some())
    }

    fn is_named(&self, path: &Path) -> bool {
        self.0.iter().any(|identity| identity.path.as_path() == path)
    }

    /// Whether any identity file exists to be told from a candidate by the object it names.
    fn has_objects(&self) -> bool {
        self.0.iter().any(|identity| identity.object.is_some())
    }

    fn named_by(&self, object: &Object) -> Option<&Path> {
        self.0
            .iter()
            .find(|identity| identity.object.as_ref() == Some(object))
            .map(|identity| identity.path.as_path())
    }
}

/// Whether `other` names the very file `path` does, `info` being the metadata of `path`: the same device and inode on
/// Unix, the same handle on Windows, where only two regular files of one size are opened (hard links are the same
/// size, which spares the opens for every other file). A lookup that fails fails the call, an `other` that is not
/// there included.
pub fn same_object(path: &Path, info: &fs::Metadata, other: &Path) -> io::Result<bool> {
    let identity = fs::metadata(other)?;
    #[cfg(windows)]
    {
        if !identity.is_file() || !can_link(info, identity.len()) {
            return Ok(false);
        }
    }
    #[cfg(any(unix, windows))]
    {
        Ok(object_at(path, Some(info))? == object_at(other, Some(&identity))?)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, info, identity);
        Ok(false)
    }
}
