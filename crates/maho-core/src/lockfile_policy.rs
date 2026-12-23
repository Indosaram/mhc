//! Port of senpi packages/coding-agent/src/core/lockfile-policy.ts.

#[cfg(unix)]
use std::io::{BufRead, BufReader, Read, Write};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const FILE_STORAGE_LOCK_STALE_MS: u64 = 30_000;
pub const FILE_STORAGE_LOCK_UPDATE_MS: u64 = 10_000;
pub const FILE_STORAGE_LOCK_RETRY_BUDGET_MS: u64 = 5_500;
pub const FILE_STORAGE_LOCK_RETRY_MIN_DELAY_MS: u64 = 100;
pub const FILE_STORAGE_LOCK_RETRY_MAX_DELAY_MS: u64 = 1_000;
pub const FILE_STORAGE_SYNC_LOCK_BUDGET_MS: u64 = 1_000;

#[cfg(unix)]
#[derive(Clone)]
pub struct FactsLockBrokerConfig {
    pub endpoint: PathBuf,
    pub auth_path: PathBuf,
    pub settings_path: PathBuf,
}

#[cfg(unix)]
static FACTS_LOCK_BROKER: OnceLock<Mutex<Option<FactsLockBrokerConfig>>> = OnceLock::new();

#[cfg(unix)]
fn broker_config() -> Option<FactsLockBrokerConfig> {
    FACTS_LOCK_BROKER.get()?.lock().ok()?.clone()
}

#[cfg(unix)]
pub fn install_facts_lock_broker(config: FactsLockBrokerConfig) {
    *FACTS_LOCK_BROKER
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(config);
}

#[cfg(unix)]
pub struct FactsLockBrokerScope;

#[cfg(unix)]
impl FactsLockBrokerScope {
    pub fn install(config: FactsLockBrokerConfig) -> Self {
        install_facts_lock_broker(config);
        Self
    }
}

#[cfg(unix)]
impl Drop for FactsLockBrokerScope {
    fn drop(&mut self) {
        clear_facts_lock_broker();
    }
}

#[cfg(unix)]
pub fn facts_lock_broker_config_from_environment() -> Result<Option<FactsLockBrokerConfig>, String>
{
    let endpoint = match std::env::var_os("MAHO_FACTS_LOCK_BROKER") {
        Some(value) => PathBuf::from(value),
        None => return Ok(None),
    };
    let auth_path = std::env::var_os("MAHO_FACTS_AUTH_LOCK_TARGET")
        .map(PathBuf::from)
        .ok_or("facts broker auth target is missing")?;
    let settings_path = std::env::var_os("MAHO_FACTS_SETTINGS_LOCK_TARGET")
        .map(PathBuf::from)
        .ok_or("facts broker settings target is missing")?;
    Ok(Some(FactsLockBrokerConfig {
        endpoint,
        auth_path,
        settings_path,
    }))
}

#[cfg(unix)]
pub fn clear_facts_lock_broker() {
    if let Some(config) = FACTS_LOCK_BROKER.get() {
        *config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
}

pub fn facts_lock_broker_enabled() -> bool {
    #[cfg(unix)]
    {
        broker_config().is_some()
    }
    #[cfg(not(unix))]
    {
        false
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialStoreBusyError {
    pub path: String,
    pub waited_ms: u64,
    /// Why the lock could not be taken although no other process held it (a full disk, a refused
    /// directory, an unreachable broker). `None` is plain contention.
    pub cause: Option<String>,
}

impl CredentialStoreBusyError {
    pub fn new(path: impl Into<String>, waited_ms: u64) -> Self {
        Self {
            path: path.into(),
            waited_ms,
            cause: None,
        }
    }

    /// The lock could not be taken for a reason other than another holder.
    pub fn unavailable(path: impl Into<String>, cause: impl std::fmt::Display) -> Self {
        Self {
            path: path.into(),
            waited_ms: 0,
            cause: Some(cause.to_string()),
        }
    }

    pub fn message(&self) -> String {
        match &self.cause {
            Some(cause) => format!(
                "Credential store lock {} could not be taken: {cause}",
                self.path
            ),
            None => format!(
                "Credential store is busy: lock {} was held for {}ms. Another omo process may be refreshing credentials; close unused sessions if contention persists.",
                self.path, self.waited_ms
            ),
        }
    }
}

impl std::fmt::Display for CredentialStoreBusyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for CredentialStoreBusyError {}

pub fn is_lock_error(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::WouldBlock
}

fn lock_dir(path: &str) -> PathBuf {
    let mut name = Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    name.push_str(".lock");
    Path::new(path).with_file_name(name)
}

#[derive(Debug)]
pub struct LockGuard {
    dir: PathBuf,
    held: Option<crate::file_lock::HeldFileLock>,
    #[cfg(unix)]
    broker: Option<UnixStream>,
    #[cfg(unix)]
    broker_key: Option<&'static str>,
}

impl LockGuard {
    pub fn path(&self) -> &Path {
        &self.dir
    }
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        if self.broker.is_some() {
            return;
        }
        if let Some(held) = &self.held {
            held.release();
            if !held.owns_directory() {
                return;
            }
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl LockGuard {
    pub fn held_lock(&self) -> Option<crate::file_lock::HeldFileLock> {
        self.held.clone()
    }
    pub fn assert_held(&self) -> Result<(), String> {
        self.held
            .as_ref()
            .map_or(Ok(()), |held| held.assert_held().map_err(|e| e.to_string()))
    }
    pub fn broker_write(&mut self, content: &str) -> Result<bool, String> {
        self.assert_held()?;
        #[cfg(unix)]
        if let Some(stream) = &mut self.broker {
            let message =
                serde_json::json!({"key": self.broker_key.unwrap_or_default(), "write": content});
            writeln!(stream, "{message}").map_err(|error| error.to_string())?;
            let mut response = Vec::new();
            BufReader::new(stream.try_clone().map_err(|error| error.to_string())?)
                .take(16 * 1024)
                .read_until(b'\n', &mut response)
                .map_err(|error| error.to_string())?;
            if response.last() != Some(&b'\n') {
                return Err("invalid broker response frame".into());
            }
            let result: BrokerResponse =
                serde_json::from_slice(&response).map_err(|error| error.to_string())?;
            return result.result.map(|()| true);
        }
        let _ = content;
        Ok(false)
    }
}

#[cfg(unix)]
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct BrokerResponse {
    result: Result<(), String>,
}

#[cfg(unix)]
fn broker_target(path: &str, config: &FactsLockBrokerConfig) -> Option<&'static str> {
    match (
        path,
        config.auth_path.to_str(),
        config.settings_path.to_str(),
    ) {
        (target, Some(auth), _) if target == auth => Some("auth"),
        (target, _, Some(settings)) if target == settings => Some("settings"),
        _ => None,
    }
}

#[cfg(unix)]
fn broker_refresh_target(path: &str, config: &FactsLockBrokerConfig) -> Option<String> {
    let auth = config.auth_path.to_str()?;
    let identity = path.strip_prefix(&format!("{auth}.refresh-"))?;
    if identity.len() == 64
        && identity
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        Some(format!("refresh:{identity}"))
    } else {
        None
    }
}

#[cfg(unix)]
fn acquire_broker_lease(
    path: &str,
    budget_ms: u64,
) -> Result<Option<LockGuard>, CredentialStoreBusyError> {
    let Some(config) = broker_config() else {
        return Ok(None);
    };
    acquire_broker_lease_with(&config, path, budget_ms)
}

/// `Ok(None)` means the broker does not arbitrate this target and the caller must take the host lock.
#[cfg(unix)]
fn acquire_broker_lease_with(
    config: &FactsLockBrokerConfig,
    path: &str,
    budget_ms: u64,
) -> Result<Option<LockGuard>, CredentialStoreBusyError> {
    let write_key = broker_target(path, config);
    // The broker only arbitrates the credential and settings targets it was bound to. Every other
    // lock target (session files, model config, pool state) keeps using the host lock: the broker
    // is an optional coordination layer, not a replacement for the file lock contract.
    let Some(key) = write_key
        .map(str::to_owned)
        .or_else(|| broker_refresh_target(path, config))
    else {
        return Ok(None);
    };
    let started = Instant::now();
    let mut stream = UnixStream::connect(&config.endpoint)
        .map_err(|error| CredentialStoreBusyError::unavailable(path, error))?;
    let timeout = Duration::from_millis(budget_ms.max(1));
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|error| CredentialStoreBusyError::unavailable(path, error))?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|error| CredentialStoreBusyError::unavailable(path, error))?;
    let request = serde_json::json!({"acquire": key, "budget_ms": budget_ms});
    writeln!(stream, "{request}")
        .map_err(|error| CredentialStoreBusyError::unavailable(path, error))?;
    let mut response = Vec::new();
    let frame_size = BufReader::new(
        stream
            .try_clone()
            .map_err(|error| CredentialStoreBusyError::unavailable(path, error))?,
    )
    .take(16 * 1024)
    .read_until(b'\n', &mut response)
    .map_err(|error| {
        // The read timeout is the broker holding the lease back for the whole budget.
        if is_lock_error(&error) {
            CredentialStoreBusyError::new(path, started.elapsed().as_millis() as u64)
        } else {
            CredentialStoreBusyError::unavailable(path, error)
        }
    })?;
    if frame_size == 0 || response.last() != Some(&b'\n') {
        return Err(CredentialStoreBusyError::unavailable(
            path,
            "invalid broker response frame",
        ));
    }
    let response: BrokerResponse = serde_json::from_slice(&response)
        .map_err(|error| CredentialStoreBusyError::unavailable(path, error))?;
    response.result.map_err(|error| {
        CredentialStoreBusyError::new(
            format!("{path}: {error}"),
            started.elapsed().as_millis() as u64,
        )
    })?;
    Ok(Some(LockGuard {
        dir: lock_dir(path),
        held: None,
        broker: Some(stream),
        broker_key: write_key,
    }))
}

/// A refresh lock is distinct from the auth-file write lock and scoped to one provider and slot.
pub fn refresh_lock_path(auth_path: &str, provider_id: &str, slot_name: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update((provider_id.len() as u64).to_be_bytes());
    hash.update(provider_id.as_bytes());
    hash.update(slot_name.as_bytes());
    format!("{auth_path}.refresh-{:x}", hash.finalize())
}

fn is_stale(dir: &Path) -> bool {
    std::fs::metadata(dir)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age.as_millis() as u64 > FILE_STORAGE_LOCK_STALE_MS)
}

fn create_lock_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir(dir)
}

fn try_acquire(
    dir: &Path,
    mut create_dir: impl FnMut(&Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    match create_dir(dir) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            if is_stale(dir) {
                reclaim_stale_lock(dir)?;
                // Another process may have taken the lock between the reclaim and this create; that is
                // contention like any other, so it must map to WouldBlock and keep the caller retrying.
                return match create_dir(dir) {
                    Ok(()) => Ok(()),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Err(
                        std::io::Error::new(std::io::ErrorKind::WouldBlock, "ELOCKED"),
                    ),
                    Err(error) => Err(error),
                };
            }
            Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "ELOCKED",
            ))
        }
        Err(error) => Err(error),
    }
}

/// Take a stale lock directory away without letting two processes both win.
///
/// Keep the sibling file in place so all reclaimers lock the same inode across replacements.
fn reclaim_stale_lock(dir: &Path) -> std::io::Result<()> {
    let reclaim = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.with_added_extension("reclaim"))?;
    reclaim.try_lock()?;
    if !is_stale(dir) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            "ELOCKED",
        ));
    }
    let claimed = dir.with_file_name(format!(
        ".{}.stale.{}",
        dir.file_name().unwrap_or_default().to_string_lossy(),
        uuid::Uuid::new_v4()
    ));
    match std::fs::rename(dir, &claimed) {
        Ok(()) => {
            // The claim is ours; a failed cleanup only leaves a directory behind, never the lock.
            let _ = std::fs::remove_dir_all(&claimed);
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        // Another racer claimed it first: report contention, not corruption.
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            "ELOCKED",
        )),
    }
}

/// Turns the lock directory `try_acquire` just created into the guard that owns it.
fn guard_for_created_dir(path: &str, dir: PathBuf) -> Result<LockGuard, CredentialStoreBusyError> {
    let held = match crate::file_lock::HeldFileLock::new(Path::new(path), &dir, None) {
        Ok(held) => held,
        Err(error) => {
            // Without an owner token no guard would ever remove the directory, and a leftover one
            // keeps every other process waiting until it goes stale.
            let _ = std::fs::remove_dir_all(&dir);
            return Err(CredentialStoreBusyError::unavailable(path, error));
        }
    };
    held.start_heartbeat();
    Ok(LockGuard {
        dir,
        held: Some(held),
        #[cfg(unix)]
        broker: None,
        #[cfg(unix)]
        broker_key: None,
    })
}

pub fn acquire_lock_sync(
    path: &str,
    budget_ms: u64,
) -> Result<LockGuard, CredentialStoreBusyError> {
    #[cfg(unix)]
    if let Some(guard) = acquire_broker_lease(path, budget_ms)? {
        return Ok(guard);
    }
    acquire_host_lock_sync(path, budget_ms)
}

/// Waits between the attempts to take one lock, within the caller's budget.
struct LockWait<'a> {
    path: &'a str,
    budget_ms: u64,
    started: Instant,
    delay_ms: u64,
    /// Whether an error is a Windows refusal that ends by itself: a lock directory whose deletion
    /// is still pending cannot be created again yet.
    transient: fn(&std::io::Error) -> bool,
}

impl<'a> LockWait<'a> {
    fn new(path: &'a str, budget_ms: u64, transient: fn(&std::io::Error) -> bool) -> Self {
        Self {
            path,
            budget_ms,
            started: Instant::now(),
            delay_ms: FILE_STORAGE_LOCK_RETRY_MIN_DELAY_MS,
            transient,
        }
    }

    /// The wait before the next attempt, or the final error once waiting cannot help. A transient
    /// refusal has the same code as a real permission problem, so at the end of the budget it is
    /// reported with its cause instead of as a busy store.
    fn next_delay(&mut self, error: std::io::Error) -> Result<Duration, CredentialStoreBusyError> {
        let held = error.kind() == std::io::ErrorKind::WouldBlock;
        let waited = self.started.elapsed().as_millis() as u64;
        if !held && (waited >= self.budget_ms || !(self.transient)(&error)) {
            return Err(CredentialStoreBusyError::unavailable(self.path, error));
        }
        if waited >= self.budget_ms {
            return Err(CredentialStoreBusyError::new(self.path, waited));
        }
        let delay = self.delay_ms.min(self.budget_ms - waited).max(1);
        self.delay_ms = (self.delay_ms * 2).min(FILE_STORAGE_LOCK_RETRY_MAX_DELAY_MS);
        Ok(Duration::from_millis(delay))
    }
}

pub fn acquire_host_lock_sync(
    path: &str,
    budget_ms: u64,
) -> Result<LockGuard, CredentialStoreBusyError> {
    acquire_host_lock_with(
        LockWait::new(path, budget_ms, maho_support::is_sharing_violation),
        create_lock_dir,
        std::thread::sleep,
    )
}

fn acquire_host_lock_with(
    mut wait: LockWait<'_>,
    mut create_dir: impl FnMut(&Path) -> std::io::Result<()>,
    mut sleep: impl FnMut(Duration),
) -> Result<LockGuard, CredentialStoreBusyError> {
    let dir = lock_dir(wait.path);
    if let Some(parent) = dir.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    loop {
        match try_acquire(&dir, &mut create_dir) {
            Ok(()) => return guard_for_created_dir(wait.path, dir),
            Err(error) => sleep(wait.next_delay(error)?),
        }
    }
}

pub async fn acquire_lock_async(
    path: &str,
    budget_ms: u64,
) -> Result<LockGuard, CredentialStoreBusyError> {
    #[cfg(unix)]
    if broker_config().is_some() {
        let owned = path.to_owned();
        return tokio::task::spawn_blocking(move || acquire_lock_sync(&owned, budget_ms))
            .await
            .map_err(|error| CredentialStoreBusyError::unavailable(path, error))?;
    }
    let dir = lock_dir(path);
    if let Some(parent) = dir.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut wait = LockWait::new(path, budget_ms, maho_support::is_sharing_violation);
    loop {
        match try_acquire(&dir, create_lock_dir) {
            Ok(()) => return guard_for_created_dir(path, dir),
            Err(error) => tokio::time::sleep(wait.next_delay(error)?).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_lock_child_process() {
        use std::io::{BufRead, Write};
        let Some(path) = std::env::var_os("MAHO_TEST_REFRESH_LOCK_CHILD") else {
            return;
        };
        let path = path.to_string_lossy();
        let _guard = acquire_host_lock_sync(&path, 0).expect("child lock");
        println!("CHILD_REFRESH_LOCK_READY");
        std::io::stdout().flush().expect("flush child event");
        let mut line = String::new();
        std::io::stdin()
            .lock()
            .read_line(&mut line)
            .expect("release");
    }

    #[tokio::test]
    async fn refresh_lock_excludes_another_process() {
        use std::process::Stdio;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let tmp = tempfile::tempdir().expect("tempdir");
        let auth = tmp.path().join("auth.json");
        let path = refresh_lock_path(&auth.to_string_lossy(), "fixture", "work");
        let mut child =
            tokio::process::Command::new(std::env::current_exe().expect("test executable"))
                .args([
                    "--exact",
                    "lockfile_policy::tests::refresh_lock_child_process",
                    "--nocapture",
                ])
                .env("MAHO_TEST_REFRESH_LOCK_CHILD", &path)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .expect("spawn child test");
        let mut output = BufReader::new(child.stdout.take().expect("child output")).lines();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(line) = output.next_line().await.expect("child output line") {
                if line.contains("CHILD_REFRESH_LOCK_READY") {
                    return;
                }
            }
            panic!("child exited before acquiring lock");
        })
        .await
        .expect("child lock deadline");
        assert!(acquire_host_lock_sync(&path, 0).is_err());
        child
            .stdin
            .take()
            .expect("child input")
            .write_all(b"release\n")
            .await
            .expect("release child");
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(5), child.wait())
                .await
                .expect("child exit deadline")
                .expect("child exit")
                .success()
        );
        assert!(acquire_host_lock_sync(&path, 0).is_ok());
    }

    #[test]
    fn acquires_and_releases_a_lock() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let target = tmp.path().join("auth.json");
        std::fs::write(&target, "{}").expect("write");
        let path = target.to_string_lossy().into_owned();
        let guard = acquire_lock_sync(&path, FILE_STORAGE_SYNC_LOCK_BUDGET_MS).expect("lock");
        assert!(guard.path().exists());
        let dir = lock_dir(&path);
        drop(guard);
        assert!(!dir.exists());
    }

    #[test]
    fn reports_a_busy_store_when_the_budget_elapses() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let target = tmp.path().join("auth.json");
        std::fs::write(&target, "{}").expect("write");
        let path = target.to_string_lossy().into_owned();
        let _held = acquire_lock_sync(&path, FILE_STORAGE_SYNC_LOCK_BUDGET_MS).expect("lock");
        let error = acquire_lock_sync(&path, 50).expect_err("busy");
        assert!(
            error
                .message()
                .starts_with("Credential store is busy: lock ")
        );
        assert!(error.message().contains("was held for"));
    }

    /// A lock directory that cannot be created for a reason other than another holder (a full disk;
    /// here a parent that is a regular file) is not a busy store: waiting never helps, and the retry
    /// classification keys on the busy message.
    #[tokio::test]
    async fn a_lock_that_cannot_be_created_is_not_reported_as_a_busy_store() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let blocker = tmp.path().join("blocker");
        std::fs::write(&blocker, "file").expect("write");
        let path = blocker.join("auth.json").to_string_lossy().into_owned();
        let blocking = acquire_host_lock_sync(&path, 50).expect_err("no lock directory");
        let asynchronous = acquire_lock_async(&path, 50)
            .await
            .expect_err("no lock directory");
        for error in [blocking, asynchronous] {
            assert!(error.cause.is_some(), "{}", error.message());
            assert!(!error.message().contains("is busy"), "{}", error.message());
            assert!(error.message().contains(&path), "{}", error.message());
        }
    }

    fn delete_pending(error: &std::io::Error) -> bool {
        error.raw_os_error() == Some(5)
    }

    #[test]
    fn a_lock_directory_that_is_still_being_deleted_is_waited_for() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        let mut refusals = 2;
        let mut waits = 0;
        let guard = acquire_host_lock_with(
            LockWait::new(&path, 60_000, delete_pending),
            |dir| {
                if refusals > 0 {
                    refusals -= 1;
                    return Err(std::io::Error::from_raw_os_error(5));
                }
                create_lock_dir(dir)
            },
            |_| waits += 1,
        )
        .expect("lock");
        assert!(guard.path().exists());
        assert_eq!(waits, 2);
    }

    #[test]
    fn a_refusal_that_outlasts_the_budget_keeps_its_cause() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        let error = acquire_host_lock_with(
            LockWait::new(&path, 0, delete_pending),
            |_| Err(std::io::Error::from_raw_os_error(5)),
            |_| panic!("the budget is used up"),
        )
        .expect_err("refused");
        let cause = std::io::Error::from_raw_os_error(5).to_string();
        assert_eq!(error.cause.as_deref(), Some(cause.as_str()));
        assert!(!error.message().contains("is busy"), "{}", error.message());
    }

    /// A directory where the owner token belongs makes the token write fail the way a full disk does.
    #[test]
    fn a_failed_owner_token_write_leaves_no_lock_directory_behind() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        let dir = lock_dir(&path);
        std::fs::create_dir_all(dir.join("owner-token")).expect("poison the token path");
        let error = guard_for_created_dir(&path, dir.clone()).expect_err("token write fails");
        assert!(error.cause.is_some(), "{}", error.message());
        assert!(!dir.exists());
    }

    /// The broker only arbitrates the credential and settings files it was bound to. Any other
    /// lock target must fall back to the host lock -- reporting it as an unsupported target would
    /// fail every unrelated lock (session files, model config, pool state) whenever a facts child
    /// has a broker installed.
    #[cfg(unix)]
    #[test]
    fn targets_outside_the_broker_binding_fall_back_to_the_host_lock() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let config = FactsLockBrokerConfig {
            endpoint: tmp.path().join("broker.sock"),
            auth_path: tmp.path().join("auth.json"),
            settings_path: tmp.path().join("settings.json"),
        };
        let unrelated = tmp.path().join("sessions.json");
        let unrelated = unrelated.to_string_lossy().into_owned();
        assert!(
            acquire_broker_lease_with(&config, &unrelated, 0)
                .expect("unknown target is not broker-arbitrated")
                .is_none()
        );
    }

    /// A target the broker does arbitrate must still be routed to it, so the fallback above does
    /// not silently bypass broker coordination.
    #[cfg(unix)]
    #[test]
    fn targets_inside_the_broker_binding_are_still_arbitrated() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let auth = tmp.path().join("auth.json");
        let config = FactsLockBrokerConfig {
            endpoint: tmp.path().join("broker.sock"),
            auth_path: auth.clone(),
            settings_path: tmp.path().join("settings.json"),
        };
        let auth = auth.to_string_lossy().into_owned();
        let error = acquire_broker_lease_with(&config, &auth, 0)
            .expect_err("a bound target never falls back to the host lock");
        assert!(error.message().contains(&auth), "{}", error.message());
        // The decisive part: no host lock was created, so the target really went to the broker
        // instead of being quietly re-routed to the file lock.
        assert!(!lock_dir(&auth).exists());
    }
}

#[cfg(test)]
mod loss_tests {
    use super::*;
    #[test]
    fn replacement_owner_is_not_deleted_or_allowed_to_write() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory
            .path()
            .join("auth.json")
            .to_string_lossy()
            .into_owned();
        let guard = acquire_host_lock_sync(&path, 0).expect("lock");
        assert!(guard.assert_held().is_ok());
        let lock_path = guard.path().to_path_buf();
        std::fs::write(lock_path.join("owner-token"), "replacement").expect("replace");
        assert!(guard.assert_held().is_err());
        drop(guard);
        assert!(lock_path.exists());
    }
}
