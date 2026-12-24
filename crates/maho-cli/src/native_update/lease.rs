use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

/// Shared lock on `R/versions/<v>.lock`, held by a running payload session for its lifetime. A session that
/// may not open that file holds the lock on the folder `R/versions/<v>` instead.
pub struct SessionLease {
    file: File,
    path: PathBuf,
}

/// Exclusive lock on `R/.update.lock`, held only by an updater; sessions never take it.
pub struct UpdateLease {
    _file: File,
}

pub(super) fn version_lock_path(root: &Path, version: &str) -> PathBuf {
    root.join("versions").join(format!("{version}.lock"))
}

/// Creates the lock file of a version that is about to be published.
pub(super) fn create_version_lock(root: &Path, version: &str) -> io::Result<()> {
    let path = version_lock_path(root, version);
    match open_lock(&path) {
        Ok(_) => {}
        // The lock file of another user, in a folder both can write.
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied && path.exists() => {}
        Err(error) => return Err(error),
    }
    share_with_everyone(&path)
}

fn open_lock(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o644);
    options.open(path)
}

/// Makes a version's lock file readable by everyone whatever the umask of its creator was, so that sessions
/// of users who cannot write the install root can share it.
fn share_with_everyone(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if std::fs::metadata(path)?.permissions().mode() & 0o444 != 0o444 {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644))?;
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Opens a version's lock file for writing. Only its owner may change the mode; for anybody else the lock
/// works as it is, so that failure does not matter.
fn open_version_lock(path: &Path) -> io::Result<File> {
    let file = open_lock(path)?;
    let _ = share_with_everyone(path);
    Ok(file)
}

/// The folder of an installed version, to be locked by sessions that may not open the lock file: `flock`
/// works on a folder too, and whoever runs a package can read its folder. `None` where that is impossible.
fn open_version_folder(root: &Path, version: &str) -> Option<File> {
    if cfg!(unix) {
        File::open(root.join("versions").join(version)).ok()
    } else {
        None
    }
}

fn lock_error(error: TryLockError, busy: &str) -> io::Error {
    match error {
        TryLockError::WouldBlock => io::Error::new(io::ErrorKind::WouldBlock, busy),
        TryLockError::Error(error) => error,
    }
}

/// Opens an existing lock file without write access. A shared lock needs only a readable handle
/// (`flock` on Unix, `LockFileEx` on Windows), so a session whose view of the install root is
/// read-only (the memory reflection/facts child under `bwrap --ro-bind / /`, a read-only mount)
/// still takes the lease its parent created and keeps the version protected from cleanup. `None` when
/// there is no lock file, or an older mhc created it under a umask that keeps this user out.
fn open_existing_lock_read_only(path: &Path, write_error: io::Error) -> io::Result<Option<File>> {
    match write_error.kind() {
        io::ErrorKind::ReadOnlyFilesystem | io::ErrorKind::PermissionDenied => {
            match OpenOptions::new().read(true).open(path) {
                Ok(file) => Ok(Some(file)),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                    ) =>
                {
                    Ok(None)
                }
                Err(error) => Err(error),
            }
        }
        _ => Err(write_error),
    }
}

impl SessionLease {
    /// `None` when no lease can exist: neither the lock file nor the folder of the version can be opened, or
    /// the filesystem has no locks. Such a session starts anyway. Only an updater can remove its package, and
    /// updaters always keep the current and the previous version.
    pub fn acquire(root: &Path, version: &str) -> io::Result<Option<Self>> {
        let path = version_lock_path(root, version);
        let file = match open_version_lock(&path) {
            Ok(file) => Some(file),
            Err(error) => open_existing_lock_read_only(&path, error)?,
        };
        // Not every filesystem that locks files locks folders as well.
        let on_folder = file.is_none();
        let Some(file) = file.or_else(|| open_version_folder(root, version)) else {
            return Ok(None);
        };
        match file.try_lock_shared() {
            Ok(()) => Ok(Some(Self { file, path })),
            Err(TryLockError::Error(error))
                if on_folder || error.kind() == io::ErrorKind::Unsupported =>
            {
                Ok(None)
            }
            Err(error) => Err(lock_error(
                error,
                "it is being repaired or removed; try again in a moment",
            )),
        }
    }

    pub(super) fn is_for(&self, root: &Path, version: &str) -> bool {
        self.path == version_lock_path(root, version)
    }

    /// Gives the lock up before the process ends, so that this process can lock the version exclusively.
    pub(super) fn release(&self) -> io::Result<()> {
        self.file.unlock()
    }
}

impl UpdateLease {
    pub fn acquire(root: &Path) -> io::Result<Self> {
        let file = open_lock(&root.join(".update.lock"))?;
        file.try_lock()
            .map_err(|error| lock_error(error, "another update is running"))?;
        Ok(Self { _file: file })
    }
}

/// Exclusive lock on a version, against sessions of both kinds (see [`SessionLease`]).
pub(super) struct ExclusiveVersion {
    _file: File,
    _folder: Option<File>,
}

/// Non-blocking exclusive lock on a version; `None` while any session holds it.
pub(super) fn try_exclusive_version(
    root: &Path,
    version: &str,
) -> io::Result<Option<ExclusiveVersion>> {
    // From here on the lock file is open to every session, so none starts to use the folder instead.
    let file = open_version_lock(&version_lock_path(root, version))?;
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(None),
        Err(TryLockError::Error(error)) => return Err(error),
    }
    let folder = open_version_folder(root, version);
    // Any other failure means that this filesystem has no locks on folders (NFS), for sessions either.
    if let Some(folder) = &folder
        && matches!(folder.try_lock(), Err(TryLockError::WouldBlock))
    {
        return Ok(None);
    }
    Ok(Some(ExclusiveVersion {
        _file: file,
        _folder: folder,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sessions_share_a_version_lock_and_updaters_exclude_each_other() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        std::fs::create_dir(root.path().join("versions"))?;
        let first = SessionLease::acquire(root.path(), "1.0.0")?;
        let second = SessionLease::acquire(root.path(), "1.0.0")?;
        assert!(try_exclusive_version(root.path(), "1.0.0")?.is_none());
        let update = UpdateLease::acquire(root.path())?;
        assert!(
            matches!(UpdateLease::acquire(root.path()), Err(e) if e.kind() == io::ErrorKind::WouldBlock)
        );
        drop(update);
        drop((first, second));
        assert!(try_exclusive_version(root.path(), "1.0.0")?.is_some());
        let _update = UpdateLease::acquire(root.path())?;
        Ok(())
    }

    #[test]
    fn a_session_is_refused_while_the_version_is_locked_exclusively() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        std::fs::create_dir(root.path().join("versions"))?;
        let repair = try_exclusive_version(root.path(), "1.0.0")?;
        assert!(repair.is_some());
        assert!(
            matches!(SessionLease::acquire(root.path(), "1.0.0"), Err(e) if e.kind() == io::ErrorKind::WouldBlock)
        );
        drop(repair);
        assert!(SessionLease::acquire(root.path(), "1.0.0")?.is_some());
        Ok(())
    }

    #[test]
    fn a_released_lease_lets_its_own_process_lock_the_version() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        std::fs::create_dir(root.path().join("versions"))?;
        let session = SessionLease::acquire(root.path(), "1.0.0")?.expect("lease");
        assert!(session.is_for(root.path(), "1.0.0"));
        assert!(!session.is_for(root.path(), "2.0.0"));
        assert!(try_exclusive_version(root.path(), "1.0.0")?.is_none());
        session.release()?;
        assert!(try_exclusive_version(root.path(), "1.0.0")?.is_some());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_published_version_lock_is_readable_by_everyone() -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir()?;
        std::fs::create_dir(root.path().join("versions"))?;
        let lock = version_lock_path(root.path(), "1.0.0");
        std::fs::write(&lock, "")?;
        std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o600))?;
        create_version_lock(root.path(), "1.0.0")?;
        assert_eq!(
            std::fs::metadata(&lock)?.permissions().mode() & 0o777,
            0o644
        );
        Ok(())
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> io::Result<u32> {
        use std::os::unix::fs::PermissionsExt;
        Ok(std::fs::metadata(path)?.permissions().mode() & 0o777)
    }

    /// Whoever opens the lock file next, session or updater, repairs the one an older mhc made under umask 077.
    #[cfg(unix)]
    #[test]
    fn a_private_version_lock_becomes_readable_by_everyone() -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir()?;
        std::fs::create_dir(root.path().join("versions"))?;
        for (version, by_session) in [("1.0.0", true), ("2.0.0", false)] {
            let lock = version_lock_path(root.path(), version);
            std::fs::write(&lock, "")?;
            std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o600))?;
            if by_session {
                drop(SessionLease::acquire(root.path(), version)?);
            } else {
                drop(try_exclusive_version(root.path(), version)?);
            }
            assert_eq!(mode(&lock)?, 0o644, "{version}");
        }
        Ok(())
    }

    /// Another user's lock file of mode 600, played by one of mode 000. The session starts, and the updater
    /// of the file's owner still sees it.
    #[cfg(unix)]
    #[test]
    fn a_session_that_may_not_open_the_lock_file_is_still_protected() -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir()?;
        let folder = root.path().join("versions/1.0.0");
        std::fs::create_dir_all(&folder)?;
        let lock = version_lock_path(root.path(), "1.0.0");
        std::fs::write(&lock, "")?;
        std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o000))?;
        let session = SessionLease::acquire(root.path(), "1.0.0")?;
        assert!(session.is_some());
        std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o600))?;
        assert!(try_exclusive_version(root.path(), "1.0.0")?.is_none());
        assert_eq!(
            super::super::retention::run(root.path(), &["2.0.0"]),
            Vec::<String>::new()
        );
        assert!(folder.is_dir(), "the version in use is kept");
        drop(session);
        assert!(try_exclusive_version(root.path(), "1.0.0")?.is_some());
        Ok(())
    }

    /// A session that cannot write the install root still shares the existing version lock, and that
    /// lock still blocks cleanup. Without a lock file it starts without a lease.
    #[cfg(unix)]
    #[test]
    fn read_only_session_shares_the_existing_version_lock() -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir()?;
        let versions = root.path().join("versions");
        std::fs::create_dir(&versions)?;
        drop(SessionLease::acquire(root.path(), "1.0.0")?);
        let lock = version_lock_path(root.path(), "1.0.0");
        std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o444))?;
        std::fs::set_permissions(&versions, std::fs::Permissions::from_mode(0o555))?;
        let writable = OpenOptions::new().write(true).open(&lock);
        let session = SessionLease::acquire(root.path(), "1.0.0");
        let missing = SessionLease::acquire(root.path(), "2.0.0");
        std::fs::set_permissions(&versions, std::fs::Permissions::from_mode(0o755))?;
        std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o644))?;
        if writable.is_ok() {
            // Running as root: permissions do not restrict access, so the read-only path cannot occur.
            return Ok(());
        }
        let session = session?;
        assert!(session.is_some());
        assert!(missing?.is_none(), "a missing lock does not stop a session");
        assert!(
            try_exclusive_version(root.path(), "1.0.0")?.is_none(),
            "read-only lease defers cleanup"
        );
        drop(session);
        assert!(try_exclusive_version(root.path(), "1.0.0")?.is_some());
        Ok(())
    }
}
