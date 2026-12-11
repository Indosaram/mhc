//! The tour's on-disk state under `<agent dir>/omo-senpi/omo-native/` (spec §4.3): the claim
//! marker `onboarding-completed` and the completion record `onboarding-completion`.

use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The claim marker (its name predates the split into claim and completion).
pub const CLAIM_FILE: &str = "onboarding-completed";
/// The completion record.
pub const COMPLETION_FILE: &str = "onboarding-completion";
/// Format version written into both files.
pub const STATE_VERSION: u64 = 2;
/// A claim without an owner is abandoned after this long.
pub const OWNERLESS_CLAIM_TTL: Duration = Duration::from_secs(12 * 60 * 60);
/// A takeover lock is held for a few file operations; one older than this was left by a
/// claimant that died while holding it.
pub const TAKEOVER_LOCK_STALE_AFTER: Duration = Duration::from_secs(2 * 60);
/// How many stale takeover locks for the same observed marker are stepped over.
const TAKEOVER_LOCK_GENERATIONS: u32 = 8;

/// `<agent dir>/omo-senpi/omo-native`.
pub fn state_dir(agent_dir: &Path) -> PathBuf {
    agent_dir.join("omo-senpi").join("omo-native")
}

/// RFC 3339 UTC with milliseconds.
pub fn iso_time(at: SystemTime) -> String {
    let millis = at.duration_since(UNIX_EPOCH).map_or(0, |elapsed| {
        i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
    });
    let stamp = jiff::Timestamp::from_millisecond(millis).unwrap_or(jiff::Timestamp::UNIX_EPOCH);
    let dt = jiff::tz::TimeZone::UTC.to_datetime(stamp);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        dt.year(),
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second(),
        dt.millisecond()
    )
}

fn parse_time(text: &str) -> Option<SystemTime> {
    let stamp = text.parse::<jiff::Timestamp>().ok()?;
    let millis = u64::try_from(stamp.as_millisecond()).ok()?;
    Some(UNIX_EPOCH + Duration::from_millis(millis))
}

/// How the tour tells whether a recorded owner still runs.
#[derive(Clone)]
pub struct ProcessProbe {
    /// Whether `pid` is running.
    pub alive: Arc<dyn Fn(u32) -> bool + Send + Sync>,
    /// The start identity of `pid`, when the platform can tell.
    pub start_identity: Arc<dyn Fn(u32) -> Option<String> + Send + Sync>,
    /// This process's pid.
    pub own_pid: u32,
}

impl Default for ProcessProbe {
    /// Liveness through `maho_config`'s pid check; no start identity.
    fn default() -> Self {
        Self {
            alive: Arc::new(|pid| maho_config::migrate::process_alive(i64::from(pid))),
            start_identity: Arc::new(|_| None),
            own_pid: std::process::id(),
        }
    }
}

impl std::fmt::Debug for ProcessProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProcessProbe")
            .field("own_pid", &self.own_pid)
            .finish_non_exhaustive()
    }
}

/// A claim this process made; releasing removes the marker only while it still carries `nonce`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Claim {
    pub nonce: String,
}

/// The state answer of the RPCs (§4.10).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub completed: bool,
    pub completed_at: Option<String>,
    pub in_progress: bool,
}

impl Snapshot {
    pub fn to_json(&self) -> Value {
        json!({
            "completed": self.completed,
            "completedAt": self.completed_at,
            "inProgress": self.in_progress,
        })
    }
}

enum Marker {
    Missing,
    /// An older marker that only says the tour ran.
    Completed {
        completed_at: Option<SystemTime>,
    },
    Held(Held),
}

struct Held {
    claimed_at: Option<SystemTime>,
    owner: Option<(u32, Option<String>)>,
    nonce: Option<String>,
}

/// The state files of one agent directory.
#[derive(Clone, Debug)]
pub struct TourState {
    dir: PathBuf,
    probe: ProcessProbe,
}

impl TourState {
    pub fn new(dir: PathBuf, probe: ProcessProbe) -> Self {
        Self { dir, probe }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn claim_path(&self) -> PathBuf {
        self.dir.join(CLAIM_FILE)
    }

    pub fn completion_path(&self) -> PathBuf {
        self.dir.join(COMPLETION_FILE)
    }

    fn read_marker(&self) -> std::io::Result<(Marker, Vec<u8>)> {
        let path = self.claim_path();
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok((Marker::Missing, Vec::new()));
            }
            Err(error) => return Err(error),
        };
        let parsed = serde_json::from_slice::<Value>(&bytes).ok();
        let claimed_at = parsed
            .as_ref()
            .and_then(|value| value.get("claimedAt"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let Some(claimed_at) = claimed_at else {
            let completed_at = parsed
                .as_ref()
                .and_then(|value| value.get("completedAt"))
                .and_then(Value::as_str)
                .and_then(parse_time)
                .or_else(|| modified(&path));
            return Ok((Marker::Completed { completed_at }, bytes));
        };
        let value = parsed.unwrap_or(Value::Null);
        let owner = value.get("owner").and_then(|owner| {
            let pid = owner.get("pid")?.as_u64()?;
            let start = owner
                .get("processStart")
                .and_then(Value::as_str)
                .map(str::to_owned);
            Some((u32::try_from(pid).ok()?, start))
        });
        Ok((
            Marker::Held(Held {
                claimed_at: parse_time(&claimed_at),
                owner,
                nonce: value
                    .get("nonce")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            }),
            bytes,
        ))
    }

    fn completion_time(&self) -> Option<SystemTime> {
        let path = self.completion_path();
        let bytes = std::fs::read(&path).ok()?;
        serde_json::from_slice::<Value>(&bytes)
            .ok()
            .and_then(|value| {
                value
                    .get("completedAt")
                    .and_then(Value::as_str)
                    .and_then(parse_time)
            })
            .or_else(|| modified(&path))
            .or(Some(UNIX_EPOCH))
    }

    /// When the tour was completed, if it was.
    pub fn completed_at(&self) -> Option<SystemTime> {
        if let Some(at) = self.completion_time() {
            return Some(at);
        }
        match self.read_marker() {
            Ok((Marker::Completed { completed_at }, _)) => Some(completed_at.unwrap_or(UNIX_EPOCH)),
            _ => None,
        }
    }

    pub fn is_completed(&self) -> bool {
        self.completed_at().is_some()
    }

    /// The welcome shows only while neither file exists.
    pub fn shows_welcome(&self) -> bool {
        !self.claim_path().exists() && !self.completion_path().exists()
    }

    fn holder_alive(&self, held: &Held) -> bool {
        match &held.owner {
            Some((pid, recorded)) => {
                if !(self.probe.alive)(*pid) {
                    return false;
                }
                match (recorded, (self.probe.start_identity)(*pid)) {
                    (Some(recorded), Some(current)) => *recorded == current,
                    _ => true,
                }
            }
            None => match held.claimed_at {
                Some(at) => !matches!(
                    SystemTime::now().duration_since(at),
                    Ok(age) if age >= OWNERLESS_CLAIM_TTL
                ),
                None => true,
            },
        }
    }

    /// Not completed and claimed by a live owner.
    pub fn in_progress(&self) -> bool {
        if self.is_completed() {
            return false;
        }
        matches!(self.read_marker(), Ok((Marker::Held(held), _)) if self.holder_alive(&held))
    }

    pub fn snapshot(&self) -> Snapshot {
        let completed_at = self.completed_at();
        Snapshot {
            completed: completed_at.is_some(),
            completed_at: completed_at.map(iso_time),
            in_progress: completed_at.is_none() && self.in_progress(),
        }
    }

    /// Whether the marker on disk is `claim`.
    pub fn holds(&self, claim: &Claim) -> bool {
        matches!(
            self.read_marker(),
            Ok((Marker::Held(Held { nonce: Some(nonce), .. }), _)) if nonce == claim.nonce
        )
    }

    fn marker_bytes(&self, nonce: &str) -> Vec<u8> {
        let start = (self.probe.start_identity)(self.probe.own_pid);
        let marker = json!({
            "claimedAt": iso_time(SystemTime::now()),
            "version": STATE_VERSION,
            "owner": {"pid": self.probe.own_pid, "processStart": start},
            "nonce": nonce,
        });
        serde_json::to_vec(&marker).unwrap_or_default()
    }

    /// Claims the tour for this process. `Ok(None)` when it is completed or held by a live owner.
    ///
    /// # Errors
    /// The state directory or the marker could not be written.
    pub fn claim(&self) -> std::io::Result<Option<Claim>> {
        if self.is_completed() {
            return Ok(None);
        }
        std::fs::create_dir_all(&self.dir)?;
        let nonce = uuid::Uuid::new_v4().to_string();
        let bytes = self.marker_bytes(&nonce);
        // A marker removed between the failed create and the read is retried once.
        for _ in 0..2 {
            match publish_exclusive(&self.claim_path(), &bytes) {
                Ok(()) => return Ok(Some(Claim { nonce })),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
            let (marker, observed) = self.read_marker()?;
            match marker {
                Marker::Missing => continue,
                Marker::Completed { .. } => return Ok(None),
                Marker::Held(held) if self.holder_alive(&held) => return Ok(None),
                Marker::Held(_) => return self.take_over(&observed, &bytes, nonce),
            }
        }
        Ok(None)
    }

    /// Replaces a gone holder's marker so that exactly one concurrent claimant wins: a lock named
    /// after the observed bytes admits one, which replaces the marker only if unchanged. A lock
    /// left behind by a claimant that died holding it goes stale after
    /// [`TAKEOVER_LOCK_STALE_AFTER`]; contenders then compete for the next generation's lock, so
    /// a crash never blocks takeovers for good.
    fn take_over(
        &self,
        observed: &[u8],
        bytes: &[u8],
        nonce: String,
    ) -> std::io::Result<Option<Claim>> {
        let Some((lock, generation)) = self.acquire_takeover_lock(observed)? else {
            return Ok(None);
        };
        let outcome = self.replace_if_unchanged(observed, bytes, nonce);
        let removed = std::fs::remove_file(&lock);
        for stale in 0..generation {
            // Stale locks of earlier generations: best effort, a leftover only costs a step.
            let _ = std::fs::remove_file(self.takeover_lock_path(observed, stale));
        }
        let claim = outcome?;
        removed?;
        Ok(claim)
    }

    fn takeover_lock_path(&self, observed: &[u8], generation: u32) -> PathBuf {
        let digest = Sha256::digest(observed);
        let hash = digest.iter().take(8).fold(String::new(), |mut hash, byte| {
            let _infallible = write!(hash, "{byte:02x}");
            hash
        });
        self.dir
            .join(format!("{CLAIM_FILE}.{hash}.{generation}.lock"))
    }

    /// The takeover lock for `observed` and its generation, or `None` while a live claimant
    /// holds one.
    fn acquire_takeover_lock(&self, observed: &[u8]) -> std::io::Result<Option<(PathBuf, u32)>> {
        for generation in 0..TAKEOVER_LOCK_GENERATIONS {
            let lock = self.takeover_lock_path(observed, generation);
            match create_exclusive(&lock, b"") {
                Ok(()) => return Ok(Some((lock, generation))),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
            let stale = modified(&lock).is_some_and(|at| {
                SystemTime::now()
                    .duration_since(at)
                    .is_ok_and(|age| age >= TAKEOVER_LOCK_STALE_AFTER)
            });
            if !stale {
                return Ok(None);
            }
        }
        Ok(None)
    }

    fn replace_if_unchanged(
        &self,
        observed: &[u8],
        bytes: &[u8],
        nonce: String,
    ) -> std::io::Result<Option<Claim>> {
        let current = match std::fs::read(self.claim_path()) {
            Ok(current) => current,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        if current != observed || self.completion_time().is_some() {
            return Ok(None);
        }
        let staged = self.dir.join(format!(".{CLAIM_FILE}.{nonce}.tmp"));
        create_exclusive(&staged, bytes)?;
        if let Err(error) = std::fs::rename(&staged, self.claim_path()) {
            let _ignored = std::fs::remove_file(&staged);
            return Err(error);
        }
        Ok(Some(Claim { nonce }))
    }

    /// Removes the marker if it still carries `claim`.
    ///
    /// # Errors
    /// The marker could not be removed.
    pub fn release(&self, claim: &Claim) -> std::io::Result<()> {
        if !self.holds(claim) {
            return Ok(());
        }
        remove_if_present(&self.claim_path())
    }

    /// Writes the completion record; an existing record is kept.
    ///
    /// # Errors
    /// The record could not be written.
    pub fn complete(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let record = json!({"completedAt": iso_time(SystemTime::now()), "version": STATE_VERSION});
        match create_exclusive(
            &self.completion_path(),
            &serde_json::to_vec(&record).unwrap_or_default(),
        ) {
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            other => other,
        }
    }

    /// Removes the completion record and the claim marker.
    ///
    /// # Errors
    /// A file could not be removed.
    pub fn reset(&self) -> std::io::Result<()> {
        remove_if_present(&self.completion_path())?;
        remove_if_present(&self.claim_path())
    }
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
}

fn remove_if_present(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// Creates `path` exclusively (mode 0600 on Unix) with `bytes`; a failed write removes it again.
pub(crate) fn create_exclusive(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = open_new_private(path)?;
    if let Err(error) = write_and_sync(&mut file, bytes) {
        drop(file);
        let _ignored = std::fs::remove_file(path);
        return Err(error);
    }
    Ok(())
}

fn open_new_private(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)
}

fn write_and_sync(file: &mut std::fs::File, bytes: &[u8]) -> std::io::Result<()> {
    file.write_all(bytes).and_then(|()| file.sync_all())
}

/// Creates `path` exclusively with its full content in one step: the bytes go to a private
/// staged file that is then hard-linked into place (the link fails if `path` exists). A process
/// that dies mid-write leaves only the staged file, never a partial `path`, which would read as
/// an older-format marker and mean "completed" forever.
fn publish_exclusive(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    publish_exclusive_with(path, bytes, write_and_sync)
}

fn publish_exclusive_with(
    path: &Path,
    bytes: &[u8],
    write: fn(&mut std::fs::File, &[u8]) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let staged = path.with_file_name(format!(".{name}.{}.tmp", uuid::Uuid::new_v4()));
    let mut file = open_new_private(&staged)?;
    let written = write(&mut file, bytes);
    drop(file);
    let linked = written.and_then(|()| match std::fs::hard_link(&staged, path) {
        Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
            // A filesystem without hard links: fall back to the exclusive create.
            create_exclusive(path, bytes)
        }
        other => other,
    });
    // The staged name is private to this call; a leftover after a failed removal is inert.
    let _ = std::fs::remove_file(&staged);
    linked
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dead_owner_state(dir: &Path) -> TourState {
        TourState::new(
            dir.to_path_buf(),
            ProcessProbe {
                alive: Arc::new(|pid| pid == 2),
                start_identity: Arc::new(|_| None),
                own_pid: 2,
            },
        )
    }

    #[test]
    fn a_claimant_dying_mid_write_leaves_no_marker() {
        // given a write that dies after the file was created but before its content landed
        let dir = tempfile::tempdir().expect("tmp");
        let path = dir.path().join(CLAIM_FILE);
        fn die(_: &mut std::fs::File, _: &[u8]) -> std::io::Result<()> {
            panic!("process died mid-write");
        }
        let crashed = std::panic::catch_unwind(|| publish_exclusive_with(&path, b"{}", die));
        assert!(crashed.is_err());
        // then no marker exists, so the tour is neither completed nor blocked
        assert!(!path.exists());
        let state = dead_owner_state(dir.path());
        assert!(!state.is_completed());
        // and a later claim writes a complete marker
        let claim = state.claim().expect("claim").expect("claimed");
        assert!(state.holds(&claim));
    }

    #[test]
    fn a_lock_left_by_a_dead_claimant_goes_stale() {
        // given a marker held by a dead owner and a takeover lock its claimant left behind
        let dir = tempfile::tempdir().expect("tmp");
        let state = dead_owner_state(dir.path());
        let marker = json!({"claimedAt": iso_time(SystemTime::now()), "version": STATE_VERSION,
                            "owner": {"pid": 1, "processStart": null}, "nonce": "gone"});
        let observed = serde_json::to_vec(&marker).expect("json");
        std::fs::write(state.claim_path(), &observed).expect("marker");
        let lock = state.takeover_lock_path(&observed, 0);
        std::fs::write(&lock, b"").expect("lock");
        // when the lock is fresh, then the takeover waits for its holder
        assert_eq!(state.claim().expect("claim"), None);
        // when the lock is older than the stale limit, then the takeover proceeds
        std::fs::File::options()
            .write(true)
            .open(&lock)
            .expect("open")
            .set_modified(SystemTime::now() - TAKEOVER_LOCK_STALE_AFTER - Duration::from_secs(1))
            .expect("mtime");
        let claim = state.claim().expect("claim").expect("taken over");
        assert!(state.holds(&claim));
        // and no lock file is left behind
        assert!(!lock.exists());
        assert!(!state.takeover_lock_path(&observed, 1).exists());
    }
}
