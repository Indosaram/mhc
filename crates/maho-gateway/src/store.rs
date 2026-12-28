//! The on-disk store: live-session endpoint records and per-session inboxes (spec §2–§4).

use maho_support::process_probe::{ProcessProbe, probe};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Environment variable naming the store root.
pub const DIR_ENV: &str = "MAHO_GATEWAY_DIR";
/// Format version written into every record.
pub const VERSION: u32 = 1;

/// The store root: `$MAHO_GATEWAY_DIR`, else `<agent dir>/gateway`.
pub fn default_root(agent_dir: &Path, env: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    match env(DIR_ENV).filter(|value| !value.trim().is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => agent_dir.join("gateway"),
    }
}

/// The turn a session is in (`id` changes at every agent start).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnState {
    pub id: String,
    pub running: bool,
}

/// A live session that accepts deliveries.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Endpoint {
    pub version: u32,
    pub session_id: String,
    pub name: Option<String>,
    pub cwd: String,
    pub pid: u32,
    pub started_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    /// Absolute path of the session JSONL file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<TurnState>,
    /// `provider/id` of the current model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
}

/// Who sent a delivery.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Sender {
    Agent {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    CommandLine {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user: Option<String>,
    },
    /// An external chat connector answering a question of a bound session.
    Connector { platform: String },
}

impl Sender {
    /// How the sender is named in the header the model reads.
    pub fn label(&self) -> String {
        match self {
            Self::Agent { session_id, name } => {
                let shown = name
                    .as_deref()
                    .filter(|name| !name.trim().is_empty())
                    .map_or_else(|| session_id.chars().take(8).collect(), str::to_owned);
                format!("session {shown}")
            }
            Self::CommandLine { user: Some(user) } if !user.trim().is_empty() => {
                format!("{user} (command line)")
            }
            Self::CommandLine { .. } => "command line".to_owned(),
            Self::Connector { platform } => format!("{platform} connector"),
        }
    }
}

/// Whether the receiver interrupts the current turn (`Steer`) or queues it (`FollowUp`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mode {
    #[serde(rename = "steer")]
    Steer,
    #[default]
    #[serde(rename = "followUp")]
    FollowUp,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Steer => "steer",
            Self::FollowUp => "followUp",
        }
    }
    /// `steer` / `followUp` (also `follow_up`, `follow-up`).
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "steer" => Some(Self::Steer),
            "followUp" | "follow_up" | "follow-up" | "followup" => Some(Self::FollowUp),
            _ => None,
        }
    }
}

/// One message waiting in a session's inbox.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Delivery {
    pub version: u32,
    pub delivery_id: String,
    pub text: String,
    pub sender: Sender,
    pub deliver_as: Mode,
    pub hop: u32,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// An undelivered earlier delivery from the same sender with the same key is replaced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collapse_key: Option<String>,
    /// The text for the model when the sender's tool set has its own message format (it names the
    /// sender itself); `None` = the gateway's header and `text`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_text: Option<String>,
}

impl Delivery {
    /// A new delivery with a fresh id and the current time.
    pub fn new(text: impl Into<String>, sender: Sender, deliver_as: Mode, hop: u32) -> Self {
        Self {
            version: VERSION,
            delivery_id: uuid::Uuid::new_v4().simple().to_string(),
            text: text.into(),
            sender,
            deliver_as,
            hop: hop.max(1),
            created_at: now(),
            summary: None,
            collapse_key: None,
            model_text: None,
        }
    }
}

/// The current time, RFC 3339 UTC with milliseconds (sorts lexicographically).
pub fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub(crate) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 200
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Writes `bytes` to `path` through a temp file in the same directory and a rename.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| std::io::Error::other("path has no parent"))?;
    fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(
        ".tmp-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    let result = (|| {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Opens (creating it) `path` and takes the OS exclusive lock on it, which other processes
/// sharing the store also honour; the lock is released when the returned file is dropped or the
/// process dies.
pub(crate) fn open_locked(path: &Path) -> std::io::Result<fs::File> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    file.lock()?;
    Ok(file)
}

pub(crate) fn json_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension().is_some_and(|ext| ext == "json")
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| !name.starts_with('.'))
                && path.is_file()
        })
        .collect();
    files.sort();
    files
}

/// Why a target did not resolve.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolveError {
    NotFound(String),
    Ambiguous(String, Vec<String>),
    SelfTarget,
}

impl std::fmt::Display for ResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(target) => write!(f, "no live session matches \"{target}\""),
            Self::Ambiguous(target, candidates) => write!(
                f,
                "\"{target}\" matches several live sessions: {}",
                candidates.join(", ")
            ),
            Self::SelfTarget => write!(f, "a session cannot send a message to itself"),
        }
    }
}

/// Serializes every read-modify-write of endpoint records in this process: the inbox poller
/// thread and the session's event handlers update the same record, and an unserialized update
/// can overwrite a newer field with a stale copy.
static ENDPOINT_LOCK: Mutex<()> = Mutex::new(());

fn endpoint_lock() -> MutexGuard<'static, ()> {
    ENDPOINT_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The gateway store rooted at a directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Store {
    root: PathBuf,
}

impl Store {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
    pub fn root(&self) -> &Path {
        &self.root
    }
    fn sessions_dir(&self) -> PathBuf {
        self.root.join("sessions")
    }
    fn endpoint_path(&self, session_id: &str) -> PathBuf {
        self.sessions_dir().join(format!("{session_id}.json"))
    }
    /// The inbox directory of `session_id`.
    pub fn inbox_dir(&self, session_id: &str) -> PathBuf {
        self.root.join("inbox").join(session_id)
    }

    /// Writes `endpoint`'s record and creates its inbox (0700 on Unix).
    ///
    /// # Errors
    /// Invalid session id or a filesystem error.
    pub fn register(&self, endpoint: &Endpoint) -> std::io::Result<()> {
        if !valid_id(&endpoint.session_id) {
            return Err(std::io::Error::other(format!(
                "invalid session id {:?}",
                endpoint.session_id
            )));
        }
        let inbox = self.inbox_dir(&endpoint.session_id);
        fs::create_dir_all(&inbox)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&inbox, fs::Permissions::from_mode(0o700));
        }
        let _guard = endpoint_lock();
        let bytes = serde_json::to_vec_pretty(endpoint).map_err(std::io::Error::other)?;
        write_atomic(&self.known_path(&endpoint.session_id), &bytes)?;
        write_atomic(&self.endpoint_path(&endpoint.session_id), &bytes)
    }

    fn known_path(&self, session_id: &str) -> PathBuf {
        self.root.join("known").join(format!("{session_id}.json"))
    }

    /// Applies `change` to the live record of `session_id` and to its `known/` copy while that
    /// copy exists: once a close has forgotten the session, a late update cannot bring it back.
    ///
    /// # Errors
    /// No live record, or a filesystem error.
    pub fn update_endpoint(
        &self,
        session_id: &str,
        change: impl FnOnce(&mut Endpoint),
    ) -> std::io::Result<Endpoint> {
        if !valid_id(session_id) {
            return Err(std::io::Error::other("invalid session id"));
        }
        let _guard = endpoint_lock();
        let mut endpoint: Endpoint =
            serde_json::from_slice(&fs::read(self.endpoint_path(session_id))?)
                .map_err(std::io::Error::other)?;
        change(&mut endpoint);
        let bytes = serde_json::to_vec_pretty(&endpoint).map_err(std::io::Error::other)?;
        let known = self.known_path(session_id);
        if known.is_file() {
            write_atomic(&known, &bytes)?;
        }
        write_atomic(&self.endpoint_path(session_id), &bytes)?;
        Ok(endpoint)
    }

    /// Applies `change` to the `known/` record of a session that is no longer live.
    ///
    /// # Errors
    /// No known record, or a filesystem error.
    pub fn update_known(
        &self,
        session_id: &str,
        change: impl FnOnce(&mut Endpoint),
    ) -> std::io::Result<Endpoint> {
        if !valid_id(session_id) {
            return Err(std::io::Error::other("invalid session id"));
        }
        let _guard = endpoint_lock();
        let path = self.known_path(session_id);
        let mut endpoint: Endpoint =
            serde_json::from_slice(&fs::read(&path)?).map_err(std::io::Error::other)?;
        change(&mut endpoint);
        let bytes = serde_json::to_vec_pretty(&endpoint).map_err(std::io::Error::other)?;
        write_atomic(&path, &bytes)?;
        Ok(endpoint)
    }

    /// Every `known/` record (sessions seen by this store, live or exited).
    pub fn known(&self) -> Vec<Endpoint> {
        json_files(&self.root.join("known"))
            .into_iter()
            .filter_map(|path| serde_json::from_slice(&fs::read(path).ok()?).ok())
            .collect()
    }

    /// Removes the `known/` record of `session_id`.
    pub fn forget(&self, session_id: &str) {
        if valid_id(session_id) {
            let _guard = endpoint_lock();
            let _ = fs::remove_file(self.known_path(session_id));
        }
    }

    fn archived_path(&self, session_id: &str) -> PathBuf {
        self.root.join("archived").join(session_id)
    }

    /// Whether `session_id` carries the archive marker.
    pub fn is_archived(&self, session_id: &str) -> bool {
        valid_id(session_id) && self.archived_path(session_id).is_file()
    }

    /// Sets or clears the archive marker of `session_id`.
    ///
    /// # Errors
    /// Invalid id or a filesystem error.
    pub fn set_archived(&self, session_id: &str, archived: bool) -> std::io::Result<()> {
        if !valid_id(session_id) {
            return Err(std::io::Error::other("invalid session id"));
        }
        let path = self.archived_path(session_id);
        if archived {
            write_atomic(&path, now().as_bytes())
        } else {
            match fs::remove_file(&path) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            }
        }
    }

    /// Deletes the pending deliveries of `session_id`; returns their ids.
    pub fn drop_pending(&self, session_id: &str) -> Vec<String> {
        self.pending(session_id)
            .into_iter()
            .filter(|(path, _)| fs::remove_file(path).is_ok())
            .map(|(_, delivery)| delivery.delivery_id)
            .collect()
    }

    /// Removes the endpoint record of `session_id` (its inbox stays for pending deliveries).
    pub fn unregister(&self, session_id: &str) {
        if valid_id(session_id) {
            let _guard = endpoint_lock();
            let _ = fs::remove_file(self.endpoint_path(session_id));
        }
    }

    /// Every parseable endpoint record, live or not.
    pub fn endpoints(&self) -> Vec<Endpoint> {
        json_files(&self.sessions_dir())
            .into_iter()
            .filter_map(|path| serde_json::from_slice(&fs::read(path).ok()?).ok())
            .collect()
    }

    /// Live endpoints, oldest first. Only a proven exit removes a record: one whose process the
    /// system does not tell about stays.
    pub fn live(&self) -> Vec<Endpoint> {
        let mut live: Vec<Endpoint> = self
            .endpoints()
            .into_iter()
            .filter(|endpoint| {
                let dead = probe(endpoint.pid) == ProcessProbe::Dead;
                if dead {
                    self.unregister(&endpoint.session_id);
                }
                !dead
            })
            .collect();
        live.sort_by(|a, b| {
            a.started_at
                .cmp(&b.started_at)
                .then(a.session_id.cmp(&b.session_id))
        });
        live
    }

    /// Resolves `target` (exact id, case-insensitive name, unique id prefix of ≥ 4 chars) among
    /// live sessions; `caller` is refused as a target.
    ///
    /// # Errors
    /// No match, several matches, or the caller itself.
    pub fn resolve(&self, target: &str, caller: Option<&str>) -> Result<Endpoint, ResolveError> {
        let target = target.trim();
        let live = self.live();
        let pick = |matches: Vec<&Endpoint>| -> Option<Result<Endpoint, ResolveError>> {
            match matches.as_slice() {
                [] => None,
                [one] => Some(if Some(one.session_id.as_str()) == caller {
                    Err(ResolveError::SelfTarget)
                } else {
                    Ok((*one).clone())
                }),
                many => Some(Err(ResolveError::Ambiguous(
                    target.to_owned(),
                    many.iter().map(|e| e.session_id.clone()).collect(),
                ))),
            }
        };
        if target.is_empty() {
            return Err(ResolveError::NotFound(target.to_owned()));
        }
        if let Some(result) = pick(live.iter().filter(|e| e.session_id == target).collect()) {
            return result;
        }
        let lower = target.to_lowercase();
        if let Some(result) = pick(
            live.iter()
                .filter(|e| e.name.as_deref().is_some_and(|n| n.to_lowercase() == lower))
                .collect(),
        ) {
            return result;
        }
        if target.chars().count() >= 4
            && let Some(result) = pick(
                live.iter()
                    .filter(|e| e.session_id.starts_with(target))
                    .collect(),
            )
        {
            return result;
        }
        Err(ResolveError::NotFound(target.to_owned()))
    }

    /// Writes `delivery` into `session_id`'s inbox.
    ///
    /// # Errors
    /// Invalid ids or a filesystem error.
    pub fn deliver(&self, session_id: &str, delivery: &Delivery) -> std::io::Result<PathBuf> {
        if !valid_id(session_id) || !valid_id(&delivery.delivery_id) {
            return Err(std::io::Error::other("invalid session or delivery id"));
        }
        let path = self
            .inbox_dir(session_id)
            .join(format!("{}.json", delivery.delivery_id));
        let bytes = serde_json::to_vec_pretty(delivery).map_err(std::io::Error::other)?;
        write_atomic(&path, &bytes)?;
        Ok(path)
    }

    /// Pending deliveries of `session_id`, oldest `created_at` first, with their files.
    pub fn pending(&self, session_id: &str) -> Vec<(PathBuf, Delivery)> {
        if !valid_id(session_id) {
            return Vec::new();
        }
        let mut pending: Vec<(PathBuf, Delivery)> = json_files(&self.inbox_dir(session_id))
            .into_iter()
            .filter_map(|path| {
                let delivery: Delivery = serde_json::from_slice(&fs::read(&path).ok()?).ok()?;
                valid_id(&delivery.delivery_id).then_some((path, delivery))
            })
            .collect();
        pending.sort_by(|a, b| {
            a.1.created_at
                .cmp(&b.1.created_at)
                .then(a.1.delivery_id.cmp(&b.1.delivery_id))
        });
        pending
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::valid_id;

    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_valid_id_rejects_path_traversal_and_empty() {
        assert!(!valid_id(""));
        let b0: u8 = kani::any();
        let b1: u8 = kani::any();
        let b2: u8 = kani::any();
        let b3: u8 = kani::any();
        kani::assume(b0 < 128 && b1 < 128 && b2 < 128 && b3 < 128);
        let bytes = [b0, b1, b2, b3];
        let has_unsafe = bytes
            .iter()
            .any(|&b| b == b'/' || b == b'\\' || b == b'.' || b == 0);
        kani::assume(has_unsafe);
        let s = std::str::from_utf8(&bytes).expect("ASCII is valid UTF-8");
        assert!(!valid_id(s));
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn proof_valid_id_accepts_safe_charset() {
        let b0: u8 = kani::any();
        let b1: u8 = kani::any();
        let b2: u8 = kani::any();
        let is_safe = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
        kani::assume(is_safe(b0) && is_safe(b1) && is_safe(b2));
        let bytes = [b0, b1, b2];
        let s = std::str::from_utf8(&bytes).expect("ASCII is valid UTF-8");
        assert!(valid_id(s));
    }
}
