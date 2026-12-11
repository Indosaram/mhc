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
            match create_exclusive(&self.claim_path(), &bytes) {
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

    /// Replaces a gone holder's marker so that exactly one concurrent claimant wins: the lock
    /// named after the observed bytes admits one, which replaces the marker only if unchanged.
    fn take_over(
        &self,
        observed: &[u8],
        bytes: &[u8],
        nonce: String,
    ) -> std::io::Result<Option<Claim>> {
        let digest = Sha256::digest(observed);
        let hash = digest.iter().take(8).fold(String::new(), |mut hash, byte| {
            let _infallible = write!(hash, "{byte:02x}");
            hash
        });
        let lock = self.dir.join(format!("{CLAIM_FILE}.{hash}.lock"));
        match create_exclusive(&lock, b"") {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => return Ok(None),
            Err(error) => return Err(error),
        }
        let outcome = self.replace_if_unchanged(observed, bytes, nonce);
        let removed = std::fs::remove_file(&lock);
        let claim = outcome?;
        removed?;
        Ok(claim)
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
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    if let Err(error) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ignored = std::fs::remove_file(path);
        return Err(error);
    }
    Ok(())
}
