//! The ensure lock of one endpoint (senpi `rpc/host-ensure-lock.ts`): the one lock every operation that
//! changes WHO serves a socket takes first (`ensureHost`, `handoffHost`, `host gc`). It is keyed by the
//! socket's transport address rather than by any agent directory, and on POSIX by the canonical spelling
//! of that address, so two installations or two spellings of one socket exclude each other.
//!
//! The lock files live in a private folder of this user, and for one release every holder also takes the
//! `daemon.lock` earlier builds lock the endpoint with. The order is always the shared lock, then `daemon.lock`;
//! they are given back in reverse.
use crate::host_daemon_paths::{
    HostDaemonPaths, create_daemon_directories, create_host_daemon_paths, spelled_host_daemon_paths,
};
use crate::host_endpoint_names::{canonical_endpoint_path, platform};
use crate::host_ensure::normalize_socket_path;
use crate::ownership_safe_lock::{
    LockError, LockRetries, OwnershipSafeLock, acquire_ownership_safe_lock,
};
use crate::socket_transport::resolve_socket_transport_address;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::time::Instant;

/// Each SQLite busy wait stays short: it blocks the loop, so a same-process holder could never finish.
const LOCK_BUSY_WAIT_MS: u64 = 100;

/// The endpoint lock every ensure of `socket` serializes on, without its `.lock` suffix.
pub fn host_ensure_lock_target(socket: &str, platform: &str) -> PathBuf {
    std::env::temp_dir()
        .join(lock_folder_name())
        .join(create_socket_lock_name(socket, platform))
}

/// The temp folder is shared by every account on Linux, so each user has a folder of their own there.
#[cfg(unix)]
fn lock_folder_name() -> String {
    format!(
        "senpi-rpc-host-locks-{}",
        rustix::process::getuid().as_raw()
    )
}
#[cfg(not(unix))]
fn lock_folder_name() -> String {
    "senpi-rpc-host-locks".to_owned()
}

/// Creates the folder of a lock `target`, private to this user. A symlink, a file or another user's folder in its
/// place is refused and left as it is.
pub fn create_host_lock_folder(target: &Path) -> std::io::Result<()> {
    let Some(folder) = target.parent() else {
        return Ok(());
    };
    if let Some(parent) = folder.parent() {
        std::fs::create_dir_all(parent)?;
    }
    maho_tool_child::socket_root::claim_private_directory(folder, true)
}

pub async fn acquire_host_ensure_lock(
    socket: &str,
    wait_ms: u64,
    platform: &str,
) -> Result<OwnershipSafeLock, LockError> {
    let target = host_ensure_lock_target(socket, platform);
    create_host_lock_folder(&target)?;
    let mut options = std::fs::OpenOptions::new();
    options.append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(&target)?;
    let mut lock_path = target.into_os_string();
    lock_path.push(".lock");
    acquire_ownership_safe_lock(&PathBuf::from(lock_path), host_ensure_lock_options(wait_ms)).await
}

/// Both locks of one endpoint. Dropping it frees them in the order of its fields.
pub struct HostEndpointLock {
    daemon: Vec<OwnershipSafeLock>,
    shared: OwnershipSafeLock,
}
impl HostEndpointLock {
    /// Gives back only `daemon.lock`: Windows deletes no open file, and a removed endpoint's directory goes while the
    /// shared lock still keeps every current build out.
    pub fn release_daemon(&mut self) -> Result<(), LockError> {
        let mut result = Ok(());
        for mut lock in self.daemon.drain(..) {
            result = result.and(lock.release());
        }
        result
    }
    pub fn release(&mut self) -> Result<(), LockError> {
        let daemon = self.release_daemon();
        self.shared.release().and(daemon)
    }
}

/// How long an ensure, a handoff and a bound stop wait for the endpoint.
pub fn host_lock_wait_ms() -> u64 {
    let env = maho_support::utf8_env();
    crate::host_startup_policy::startup_envelope(Some(
        crate::host_stalled_evidence::child_stalled_stop_max_ms(&env),
    ))
    .lock_wait
}

/// Locks the endpoint `socket` and answers its directory under `agent_dir`, chosen and created inside the lock.
pub async fn lock_host_endpoint(
    socket: &str,
    agent_dir: &Path,
    wait_ms: u64,
) -> Result<(HostDaemonPaths, HostEndpointLock), LockError> {
    let locked = async {
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        let shared = acquire_host_ensure_lock(socket, wait_ms, platform()).await?;
        let paths = create_host_daemon_paths(socket, agent_dir);
        create_daemon_directories(&paths).map_err(|error| error.source)?;
        let mut lock = HostEndpointLock {
            daemon: Vec::new(),
            shared,
        };
        lock_daemon_directory(&mut lock, &paths, deadline).await?;
        // An earlier build that spells the socket this way locks the directory it named by the spelling.
        if let Some(spelled) = spelled_host_daemon_paths(socket, agent_dir)
            && spelled.dir != paths.dir
        {
            match lock_daemon_directory(&mut lock, &spelled, deadline).await {
                // That build's gc removed the directory meanwhile: nobody can hold a lock there.
                Err(_) if !spelled.dir.exists() => {}
                result => result?,
            }
        }
        Ok::<_, LockError>((paths, lock))
    };
    locked.await.map_err(|error| match error {
        error if error.is_busy() => LockError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            crate::host_startup_policy::ensure_lock_wait_detail(wait_ms),
        )),
        LockError::Sqlite(error) => LockError::Io(std::io::Error::other(format!(
            "RPC host ensure lock cannot be used: {error}"
        ))),
        other => other,
    })
}

/// Locks the endpoint `socket` for work on one existing directory of it, whichever build named that directory.
pub async fn lock_host_directory(
    socket: &str,
    paths: &HostDaemonPaths,
    wait_ms: u64,
) -> Result<HostEndpointLock, LockError> {
    let deadline = Instant::now() + Duration::from_millis(wait_ms);
    let mut lock = HostEndpointLock {
        daemon: Vec::new(),
        shared: acquire_host_ensure_lock(socket, wait_ms, platform()).await?,
    };
    lock_daemon_directory(&mut lock, paths, deadline).await?;
    Ok(lock)
}

async fn lock_daemon_directory(
    lock: &mut HostEndpointLock,
    paths: &HostDaemonPaths,
    deadline: Instant,
) -> Result<(), LockError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    let retries = host_ensure_lock_options(remaining.as_millis() as u64);
    lock.daemon
        .push(acquire_ownership_safe_lock(&paths.lock_file, retries).await?);
    Ok(())
}

pub fn host_ensure_lock_options(wait_ms: u64) -> LockRetries {
    LockRetries {
        retries: wait_ms.div_ceil(LOCK_BUSY_WAIT_MS) as u32,
        min_timeout: Duration::from_millis(20),
        max_timeout: Duration::from_millis(LOCK_BUSY_WAIT_MS),
    }
}

fn create_socket_lock_name(socket: &str, platform: &str) -> String {
    hex::encode(Sha256::digest(
        socket_lock_address(socket, platform).as_bytes(),
    ))[..32]
        .to_owned()
}

/// One address per PHYSICAL socket: the canonical endpoint path on POSIX; named pipes and abstract
/// sockets have no directory to resolve.
fn socket_lock_address(socket: &str, platform: &str) -> String {
    let socket = normalize_socket_path(socket);
    if platform == "win32" || socket.starts_with('\0') {
        return resolve_socket_transport_address(socket, platform, None)
            .unwrap_or_else(|_| socket.to_owned());
    }
    canonical_endpoint_path(socket, platform)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_spellings_of_one_socket_share_one_lock() {
        let dir = tempfile::tempdir().expect("tempdir");
        let plain = dir.path().join("h.sock").to_string_lossy().into_owned();
        let dotted = format!("{}/./h.sock", dir.path().display());
        assert_eq!(
            host_ensure_lock_target(&plain, "linux"),
            host_ensure_lock_target(&dotted, "linux")
        );
        let name = host_ensure_lock_target(&plain, "linux");
        assert_eq!(name.file_name().map(|name| name.len()), Some(32));
    }

    #[test]
    fn retries_cover_the_wait_in_busy_slices() {
        let options = host_ensure_lock_options(2_050);
        assert_eq!(options.retries, 21);
        assert_eq!(options.max_timeout, Duration::from_millis(100));
    }

    #[cfg(unix)]
    #[test]
    fn the_lock_folder_is_private_and_a_planted_one_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let target = host_ensure_lock_target("/a/b.sock", "linux");
        let uid = rustix::process::getuid().as_raw().to_string();
        assert!(
            target
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|name| name.to_string_lossy().ends_with(&uid))
        );
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("locks");
        std::fs::create_dir(&folder).unwrap();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).unwrap();
        create_host_lock_folder(&folder.join("name")).unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&folder), 0o700);
        let victim = temp.path().join("victim");
        std::fs::create_dir(&victim).unwrap();
        std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o755)).unwrap();
        let planted = temp.path().join("planted");
        std::os::unix::fs::symlink(&victim, &planted).unwrap();
        assert!(create_host_lock_folder(&planted.join("name")).is_err());
        assert_eq!(mode(&victim), 0o755, "the planted target is left alone");
    }

    #[test]
    fn a_unix_scheme_does_not_change_the_lock() {
        assert_eq!(
            host_ensure_lock_target("unix:///a/b.sock", "linux"),
            host_ensure_lock_target("/a/b.sock", "linux")
        );
    }

    /// Two installations - two agent directories - and two spellings of one socket exclude each other, and the
    /// `daemon.lock` of an earlier build is respected.
    #[tokio::test]
    async fn one_endpoint_has_one_holder_for_every_agent_dir_spelling_and_build() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("h.sock").to_string_lossy().into_owned();
        let spelled = format!("{}/./h.sock", temp.path().display());
        let (one, two) = (temp.path().join("one"), temp.path().join("two"));
        let (paths, mut held) = lock_host_endpoint(&socket, &one, 0).await.unwrap();
        let busy = lock_host_endpoint(&spelled, &two, 0).await.map(drop);
        assert!(
            matches!(&busy, Err(LockError::Io(error)) if error.kind() == std::io::ErrorKind::TimedOut),
            "{busy:?}"
        );
        held.release_daemon().unwrap();
        assert!(lock_host_endpoint(&spelled, &two, 0).await.is_err());
        held.release().unwrap();
        let mut earlier =
            acquire_ownership_safe_lock(&paths.lock_file, host_ensure_lock_options(0))
                .await
                .unwrap();
        assert!(lock_host_endpoint(&socket, &one, 0).await.is_err());
        earlier.release().unwrap();
        let (_, mut free) = lock_host_endpoint(&socket, &one, 0).await.unwrap();
        free.release().unwrap();
    }

    /// A lock file SQLite cannot use is reported as what it is: nobody holds the lock, and no wait has run out.
    #[tokio::test]
    async fn a_broken_lock_file_is_not_reported_as_an_expired_wait() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("h.sock").to_string_lossy().into_owned();
        let paths = create_host_daemon_paths(&socket, temp.path());
        create_daemon_directories(&paths).unwrap();
        std::fs::write(&paths.lock_file, "not a database ".repeat(100)).unwrap();
        let error = lock_host_endpoint(&socket, temp.path(), 60_000)
            .await
            .map(drop)
            .unwrap_err();
        assert!(
            matches!(&error, LockError::Io(error) if error.kind() != std::io::ErrorKind::TimedOut),
            "{error:?}"
        );
        assert!(error.to_string().contains("not a database"), "{error}");
    }

    #[tokio::test]
    async fn the_directory_an_earlier_build_named_by_the_spelling_is_locked_too() {
        let temp = tempfile::tempdir().unwrap();
        let spelled = format!("{}/./h.sock", temp.path().display());
        let earlier_dir = temp
            .path()
            .join("rpc-host-daemon")
            .join(crate::host_endpoint_names::directory_name_of(&spelled));
        std::fs::create_dir_all(&earlier_dir).unwrap();
        let mut earlier = acquire_ownership_safe_lock(
            &earlier_dir.join("daemon.lock"),
            host_ensure_lock_options(0),
        )
        .await
        .unwrap();
        assert!(lock_host_endpoint(&spelled, temp.path(), 0).await.is_err());
        earlier.release().unwrap();
        let (paths, mut lock) = lock_host_endpoint(&spelled, temp.path(), 0).await.unwrap();
        assert_ne!(paths.dir, earlier_dir);
        lock.release().unwrap();
    }

    #[tokio::test]
    async fn the_lock_is_acquired_and_released() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir
            .path()
            .join("lock-test.sock")
            .to_string_lossy()
            .into_owned();
        let mut lock = acquire_host_ensure_lock(&socket, 200, "linux")
            .await
            .expect("lock");
        lock.release().expect("release");
    }
}
