//! The local sync port: `mhc memory sync-export`, `sync-apply` and `sync-identities`.
//!
//! Spec: `docs/cleanroom/specs/memory-engine.md` §3.6. A transport outside mhc (the Ferryx
//! supervisor exchange) moves rows between the owner's machines; it never touches the store, its
//! locks or the recall banks itself. A row is one committed content file of an identity's repo or
//! one memory of the identity's recall bank. Export diffs the store against what this machine last
//! synced (kept in `runtime/sync/state.json`, never in the repo); apply merges rows under the
//! memory writer lock with the adoption merge rules (`crate::adoption`): append-style files are
//! unioned, any other concurrent edit keeps the local file and writes the peer's version beside it
//! as `<path>.sync-conflict-<yyyymmdd>-<machine>.md`, and a delete travels as a tombstone.
//!
//! The caller keeps the ancestry of the versions, so apply answers for each row what this store
//! holds for its key now and whether that contains the row's version, and export names the
//! versions whose conflict copy the owner removed and the identities whose memory a row came from.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::adoption::{conflict_path, is_union_path, union_text};
use crate::banks::{Banks, DEFAULT_BANK, Scoping, bank_scope, identity_bank};
use crate::engine::{
    EngineConfig, MAX_PROJECTED_FILE_BYTES, MemoryStore, OnDisk, is_content_path, now_iso,
    read_if_there, safe_form, text_if_there, write_atomic,
};
use crate::store::{Store, sha256_hex};

/// The largest content one row carries: the size the engine still projects.
pub const MAX_CONTENT_BYTES: usize = MAX_PROJECTED_FILE_BYTES as usize;
/// The largest `sync-apply` input.
pub const MAX_INPUT_BYTES: usize = 64 * 1024 * 1024;
/// Path segments that never leave or enter a store: machine state, not memory.
pub const EXCLUDED_SEGMENTS: [&str; 5] = [
    "runtime",
    "locks",
    "reflection-slots",
    "transient-runs",
    "recall-wake",
];
const CONFLICT_MARKER: &str = ".sync-conflict-";
/// `<memory root>/sync-machine.json`: this machine's sync id, shared by every identity.
pub const MACHINE_FILE: &str = "sync-machine.json";
const STATE_DIR: &str = "sync";
const STATE_FILE: &str = "state.json";
const JOURNAL_FILE: &str = "apply-journal.json";
const NONCE_TRAILER: &str = "Sync-Apply:";
const MAX_MACHINE_CHARS: usize = 64;
const MAX_RECALL_ID_CHARS: usize = 128;
const MAX_HLC_COUNTER: u32 = 999_999;
/// How far ahead of this machine's clock a peer's hlc may be and still advance it.
const MAX_CLOCK_SKEW_MS: u64 = 5 * 60 * 1000;
/// What a caller may rely on, in `sync-identities` as `sync_contract`. 2: apply outcomes carry
/// `holds_sha256` and `contains`, export rows `merged` and `shared_with`, a version that returns
/// with a newer hlc, or names the synced text as its parent, is applied again, and a settled
/// conflict is exported as a new event.
pub const SYNC_CONTRACT: u32 = 2;
/// Versions one export row names as merged at most, the latest ones.
const MAX_MERGED: usize = 32;
/// `runtime/sync/bank.json`: the recall bank sessions of this identity write to.
pub const BANK_FILE: &str = "bank.json";

fn now_ms() -> u64 {
    u64::try_from(jiff::Timestamp::now().as_millisecond()).unwrap_or_default()
}

/// Token prefixes of credentials, the rule of Ferryx `ferryx-hub` `memory_import::looks_like_secret`.
const SECRET_PREFIXES: [&str; 10] = [
    "sk-",
    "ghp_",
    "github_pat_",
    "xox",
    "AKIA",
    "xapp-",
    "sk_live_",
    "glpat-",
    "AIza",
    "eyJ",
];

/// A secret, token, password or API key name followed by an assignment, or a bearer credential.
static SECRET_SHAPE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r#"(?i)(secret|token|passw|api[_-]?key)\w*\s*["']?\s*[=:]|\bbearer\s+\S{8,}"#).ok()
});

/// Whether `text` holds something shaped like a credential: a PEM block, a credential name with an
/// assignment, a bearer credential, or a token that starts with a known key prefix. The same rule
/// Ferryx applies before its own exchange, so neither side lets a secret leave the machine.
pub fn looks_like_secret(text: &str) -> bool {
    text.contains("-----BEGIN")
        || SECRET_SHAPE
            .as_ref()
            .is_some_and(|shape| shape.is_match(text))
        || text
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
            .any(|token| {
                SECRET_PREFIXES
                    .iter()
                    .any(|prefix| token.starts_with(prefix))
            })
}

/// Whether the repo path `path` is synced: memory content (§4.1), not a `.sync-conflict-` copy,
/// and no segment names machine state.
pub fn syncable_path(path: &str) -> bool {
    is_content_path(path)
        && !path.contains(CONFLICT_MARKER)
        && !path.contains('\\')
        && path.split('/').all(|segment| {
            !matches!(segment, "" | "." | "..") && !EXCLUDED_SEGMENTS.contains(&segment)
        })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RowKind {
    File,
    Recall,
}

impl RowKind {
    fn name(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Recall => "recall",
        }
    }
}

/// One synced row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncRow {
    pub kind: RowKind,
    /// The repo path of a file, the memory id of a recall row.
    pub key: String,
    /// Empty for a tombstone.
    #[serde(default)]
    pub content: String,
    /// SHA-256 of `content`; for a tombstone, of the version it deletes.
    pub content_sha256: String,
    /// The version this one replaces, as the exporting machine last synced it.
    #[serde(default)]
    pub parent_sha256: Option<String>,
    #[serde(default)]
    pub deleted: bool,
    pub origin_machine: String,
    /// Hybrid logical clock `<unix ms, 13 digits>.<counter, 6 digits>.<machine>`.
    pub hlc: String,
    /// Versions this one replaces besides its parent. An export names those that were kept beside
    /// the file until the owner removed their `.sync-conflict-` copy; a transport may add all it
    /// knows of, and an apply then removes their copies here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub merged: Vec<MergedVersion>,
    /// Export only: other identities of this machine this memory came from or is shared with (an
    /// adopted store, a recall bank both write).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared_with: Vec<String>,
}

/// A peer's version of a memory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergedVersion {
    pub content_sha256: String,
    pub hlc: String,
}

/// The content of a recall row: one working memory of the recall bank.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecallRecord {
    pub content: String,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default = "default_importance")]
    pub importance: f64,
    #[serde(default)]
    pub timestamp: Option<String>,
    #[serde(default)]
    pub metadata: Option<String>,
    #[serde(default)]
    pub valid_until: Option<String>,
    #[serde(default)]
    pub memory_type: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
}

fn default_importance() -> f64 {
    0.5
}

impl RecallRecord {
    fn to_content(&self) -> Result<String, String> {
        serde_json::to_string(self).map_err(|error| error.to_string())
    }
}

/// Where the port works and who it is.
#[derive(Clone, Debug)]
pub struct SyncContext {
    /// The memory root (`agents/<identity>/` lives under it).
    pub root: PathBuf,
    /// The recall data directory (`banks/<bank>/mnemopi.db` lives under it).
    pub data_dir: PathBuf,
    pub machine: String,
}

/// This machine's sync id, created once under the memory root as `<host>-<8 hex>`.
pub fn machine_id(root: &Path) -> Result<String, String> {
    let path = root.join(MACHINE_FILE);
    let read = |path: &Path| {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|value| value.get("machine")?.as_str().map(str::to_owned))
            .filter(|machine| valid_machine(machine))
    };
    if let Some(machine) = read(&path) {
        return Ok(machine);
    }
    std::fs::create_dir_all(root).map_err(|error| format!("{}: {error}", root.display()))?;
    let host: String = safe_form(&crate::host_identity::hostname())
        .chars()
        .take(32)
        .collect();
    let suffix: String = crate::random_ids::random_id().chars().take(8).collect();
    let machine = format!("{}-{suffix}", host.trim_matches(['-', '.']));
    let body = serde_json::json!({ "machine": machine }).to_string();
    // `create_new`: when two processes race, one id wins and both read it back.
    let created = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .and_then(|mut file| std::io::Write::write_all(&mut file, body.as_bytes()));
    match created {
        Ok(()) => Ok(machine),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            read(&path).ok_or_else(|| format!("{}: unreadable sync machine id", path.display()))
        }
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

fn valid_machine(machine: &str) -> bool {
    !machine.is_empty()
        && machine.chars().count() <= MAX_MACHINE_CHARS
        && machine
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn valid_recall_id(id: &str) -> bool {
    !id.is_empty()
        && id.chars().count() <= MAX_RECALL_ID_CHARS
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.'))
}

fn valid_sha(sha: &str) -> bool {
    sha.len() == 64 && sha.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'))
}

fn parse_hlc(hlc: &str) -> Option<(u64, u32, &str)> {
    let mut parts = hlc.splitn(3, '.');
    let wall = parts.next()?;
    let counter = parts.next()?;
    let machine = parts.next()?;
    (wall.len() == 13 && counter.len() == 6 && valid_machine(machine)).then_some(())?;
    Some((wall.parse().ok()?, counter.parse().ok()?, machine))
}

fn hlc_newer(left: &str, right: &str) -> bool {
    match (parse_hlc(left), parse_hlc(right)) {
        (Some(left), Some(right)) => left > right,
        (Some(_), None) => true,
        _ => false,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Clock {
    wall_ms: u64,
    counter: u32,
}

/// What this machine last synced of one row.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Known {
    sha: String,
    hlc: String,
    #[serde(default)]
    deleted: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportRecord {
    pub at: String,
    pub cursor: String,
    pub rows: usize,
    pub full: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyRecord {
    pub at: String,
    pub machines: Vec<String>,
    pub rows: usize,
    pub applied: usize,
    pub refused: usize,
    pub conflicts: usize,
}

/// A peer's version kept as the `.sync-conflict-` file `path` beside the file `key`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Beside {
    path: String,
    key: String,
    version: MergedVersion,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictRecord {
    pub at: String,
    pub path: String,
    pub machine: String,
}

/// The per-identity sync state in `runtime/sync/state.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncState {
    #[serde(default)]
    generation: u64,
    #[serde(default)]
    clock: Clock,
    #[serde(default)]
    files: BTreeMap<String, Known>,
    #[serde(default)]
    recall: BTreeMap<String, Known>,
    /// The bank each synced memory was last seen in.
    #[serde(default)]
    recall_banks: BTreeMap<String, String>,
    /// `<kind>\t<key>\t<sha>\t<deleted>` of every row applied or exported, with its latest hlc: a row
    /// is applied again only when it returns with a newer one (a revert, a recreated file).
    #[serde(default, deserialize_with = "read_seen")]
    seen: BTreeMap<String, String>,
    #[serde(default)]
    pub last_export: Option<ExportRecord>,
    #[serde(default)]
    pub last_apply: Option<ApplyRecord>,
    #[serde(default)]
    pub last_conflict: Option<ConflictRecord>,
    /// Every `.sync-conflict-` file apply wrote; the ones still in the repo are pending.
    #[serde(default)]
    pub conflicts: Vec<String>,
    /// The versions behind the conflict copies that are still there.
    #[serde(default)]
    beside: Vec<Beside>,
    /// By file: the versions whose conflict copy the owner removed.
    #[serde(default)]
    merged: BTreeMap<String, Vec<MergedVersion>>,
}

/// Earlier builds kept `seen` as a list without the hlc.
fn read_seen<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<BTreeMap<String, String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Seen {
        Timed(BTreeMap<String, String>),
        Listed(Vec<String>),
    }
    Ok(match Seen::deserialize(input)? {
        Seen::Timed(seen) => seen,
        Seen::Listed(keys) => keys.into_iter().map(|key| (key, String::new())).collect(),
    })
}

impl SyncState {
    fn cursor(&self, machine: &str) -> String {
        format!("v1.{machine}.{}", self.generation)
    }

    fn tick(&mut self, machine: &str) -> String {
        if now_ms() > self.clock.wall_ms {
            self.clock = Clock {
                wall_ms: now_ms(),
                counter: 0,
            };
        } else if self.clock.counter >= MAX_HLC_COUNTER {
            self.clock = Clock {
                wall_ms: self.clock.wall_ms + 1,
                counter: 0,
            };
        } else {
            self.clock.counter += 1;
        }
        format!(
            "{:013}.{:06}.{machine}",
            self.clock.wall_ms, self.clock.counter
        )
    }

    /// Move the clock past a peer's `hlc`, unless that clock runs more than [`MAX_CLOCK_SKEW_MS`]
    /// ahead of this machine's: a peer with a wrong clock must not drag every later stamp with it.
    fn observe(&mut self, hlc: &str) {
        if let Some((wall_ms, counter, _)) = parse_hlc(hlc)
            && wall_ms <= now_ms() + MAX_CLOCK_SKEW_MS
            && (wall_ms, counter) > (self.clock.wall_ms, self.clock.counter)
        {
            self.clock = Clock { wall_ms, counter };
        }
    }

    fn see(&mut self, key: String, hlc: &str) {
        let at = self.seen.entry(key).or_default();
        if hlc_newer(hlc, at) {
            hlc.clone_into(at);
        }
    }

    /// Move the conflict copies that are gone from `there` to the merged versions of their file.
    /// Returns the files they belonged to.
    fn settle_conflicts(&mut self, there: &dyn Fn(&str) -> bool) -> BTreeSet<String> {
        let mut settled = BTreeSet::new();
        for beside in std::mem::take(&mut self.beside) {
            if there(&beside.path) {
                self.beside.push(beside);
                continue;
            }
            let merged = self.merged.entry(beside.key.clone()).or_default();
            merged.retain(|version| *version != beside.version);
            merged.push(beside.version);
            let extra = merged.len().saturating_sub(MAX_MERGED);
            merged.drain(..extra);
            settled.insert(beside.key);
        }
        settled
    }

    fn known(&mut self, kind: RowKind) -> &mut BTreeMap<String, Known> {
        match kind {
            RowKind::File => &mut self.files,
            RowKind::Recall => &mut self.recall,
        }
    }
}

fn seen_key(kind: RowKind, key: &str, sha: &str, deleted: bool) -> String {
    format!("{}\t{key}\t{sha}\t{deleted}", kind.name())
}

fn state_path(store: &MemoryStore) -> PathBuf {
    store.paths.runtime.join(STATE_DIR).join(STATE_FILE)
}

fn journal_path(store: &MemoryStore) -> PathBuf {
    store.paths.runtime.join(STATE_DIR).join(JOURNAL_FILE)
}

/// The sync state of `store`; a malformed file reads as no state (the next export is full), one that
/// cannot be read is an error, since the next write would replace it.
pub fn read_state(store: &MemoryStore) -> Result<Option<SyncState>, String> {
    let Some(bytes) = read_if_there(&state_path(store))? else {
        return Ok(None);
    };
    match serde_json::from_slice(&bytes) {
        Ok(state) => Ok(Some(state)),
        Err(error) => {
            crate::engine::warn(&format!(
                "memory sync: {} is unreadable ({error}); the next export is a full one",
                state_path(store).display()
            ));
            Ok(None)
        }
    }
}

fn write_state(store: &MemoryStore, state: &SyncState) -> Result<(), String> {
    let text = serde_json::to_string_pretty(state).map_err(|error| error.to_string())?;
    write_atomic(&state_path(store), text.as_bytes())
}

/// A row the port did not export or apply, and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Refusal {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<RowKind>,
    pub key: String,
    pub reason: String,
    /// Apply only: the same row is refused again until this store is set up differently or the row
    /// changes, so there is no use in sending it every round.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub permanent: bool,
}

impl Refusal {
    fn permanent(mut self) -> Self {
        self.permanent = true;
        self
    }

    fn new(kind: RowKind, key: &str, reason: impl Into<String>) -> Self {
        Self {
            index: None,
            kind: Some(kind),
            key: key.to_owned(),
            reason: reason.into(),
            permanent: false,
        }
    }
}

/// What `sync-export` prints.
#[derive(Clone, Debug, Serialize)]
pub struct ExportOutput {
    pub identity_key: String,
    pub machine: String,
    pub since: Option<String>,
    pub cursor: String,
    /// The cursor was not this store's current one, so every row is listed.
    pub full: bool,
    pub rows: Vec<SyncRow>,
    /// Rows kept back because they look like a secret.
    pub refused: Vec<Refusal>,
    /// Rows kept back because they are over [`MAX_CONTENT_BYTES`].
    pub skipped: Vec<Refusal>,
}

/// The store of `identity`, which must already exist under the memory root.
fn existing_store(root: &Path, identity: &str) -> Result<MemoryStore, String> {
    let shaped = !identity.is_empty()
        && identity != "."
        && identity != ".."
        && !identity.contains(['/', '\\'])
        && identity.chars().all(|c| !c.is_control());
    if !shaped {
        return Err(format!("invalid identity key: {identity:?}"));
    }
    let store = MemoryStore::new(root, identity);
    if !store.paths.repo.join(".git").is_dir() || store.head().is_none() {
        return Err(format!(
            "no memory store for identity {identity} at {}",
            store.paths.repo.display()
        ));
    }
    Ok(store)
}

/// The recall banks sessions of one identity wrote to (`runtime/sync/bank.json`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BankRecord {
    #[serde(default)]
    pub banks: BTreeSet<String>,
    /// A session of this identity ran with `Scoping::Global`: its memories went to the shared
    /// default bank, which is never synced.
    #[serde(default)]
    pub global: bool,
}

fn bank_record_path(store: &MemoryStore) -> PathBuf {
    store.paths.runtime.join(STATE_DIR).join(BANK_FILE)
}

fn read_bank_record(store: &MemoryStore) -> Result<BankRecord, String> {
    Ok(read_if_there(&bank_record_path(store))?
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default())
}

/// Add the bank a session of `store` writes to (`bank_scope(scoping, cwd).bank`) to the banks the
/// sync port reads and writes, so a memory stays synced whichever directory wrote it.
pub fn record_bank(store: &MemoryStore, scoping: Scoping, cwd: &Path) -> Result<(), String> {
    let mut record = read_bank_record(store)?;
    let before = record.clone();
    let bank = bank_scope(scoping, cwd).bank;
    if scoping == Scoping::Global || bank == DEFAULT_BANK {
        record.global = true;
    } else {
        record.banks.insert(bank);
    }
    if record == before && bank_record_path(store).is_file() {
        return Ok(());
    }
    let text = serde_json::to_string(&record).map_err(|error| error.to_string())?;
    write_atomic(&bank_record_path(store), text.as_bytes())
}

/// The recall banks of `store`, the one new memories go to first: the banks its sessions
/// recorded, else the bank named by the identity. Empty when its sessions only wrote the shared
/// default bank. An identity whose name does not form a bank name is refused.
pub fn banks_of(store: &MemoryStore) -> Result<Vec<String>, String> {
    let record = read_bank_record(store)?;
    let named = identity_bank(&store.identity);
    if record.banks.is_empty() {
        if record.global {
            return Ok(Vec::new());
        }
        return named
            .map(|bank| vec![bank])
            .ok_or_else(|| format!("identity {} names no recall bank", store.identity));
    }
    let mut banks: Vec<String> = record.banks.into_iter().collect();
    if let Some(named) = named
        && let Some(at) = banks.iter().position(|bank| *bank == named)
    {
        banks.swap(0, at);
    }
    Ok(banks)
}

/// The open recall banks of one identity.
struct RecallBanks {
    banks: Vec<(String, Store)>,
}

impl RecallBanks {
    /// Open the banks of `store`; with `create`, the first is created when missing.
    fn open(data_dir: &Path, store: &MemoryStore, create: bool) -> Result<Self, String> {
        let layout = Banks::new(data_dir);
        let mut banks = Vec::new();
        for (index, bank) in banks_of(store)?.into_iter().enumerate() {
            let path = layout.db_path(&bank)?;
            if path.is_file() || (create && index == 0) {
                banks.push((bank, Store::open(&path, crate::extension::AGENT_SESSION)?));
            }
        }
        Ok(Self { banks })
    }

    fn find(&self, id: &str) -> Result<Option<(&Store, RecallRecord)>, String> {
        for (_, bank) in &self.banks {
            if let Some(record) = bank.sync_record(id)? {
                return Ok(Some((bank, record)));
            }
        }
        Ok(None)
    }

    fn first(&self) -> Result<&Store, String> {
        self.banks.first().map(|(_, bank)| bank).ok_or_else(|| {
            "recall sync is off: this identity's sessions use the shared default bank".to_owned()
        })
    }
}

const RECALL_OFF_GLOBAL: &str = "recall sync is off: global scoping";

/// How one recall row landed: its outcome, whether it changed the bank, the version its id holds
/// now, and the version (and whether it is a tombstone) this machine last synced, `None` when the
/// row was not taken.
struct RecallLanding {
    name: &'static str,
    changed: bool,
    holds: Option<String>,
    known: Option<(String, bool)>,
}

fn apply_recall(banks: &RecallBanks, row: &SyncRow) -> Result<RecallLanding, String> {
    let found = banks.find(&row.key)?;
    let existing_sha = found
        .as_ref()
        .map(|(_, record)| record.to_content())
        .transpose()?
        .map(|text| sha256_hex(&text));
    if row.deleted {
        return Ok(match (&found, existing_sha.as_deref()) {
            (Some((bank, _)), Some(sha)) if sha == row.content_sha256 => {
                bank.sync_delete(&row.key)?;
                RecallLanding {
                    name: "removed",
                    changed: true,
                    holds: None,
                    known: Some((row.content_sha256.clone(), true)),
                }
            }
            (Some(_), _) => RecallLanding {
                name: "kept-local",
                changed: false,
                holds: existing_sha.clone(),
                known: None,
            },
            (None, _) => RecallLanding {
                name: "unchanged",
                changed: false,
                holds: None,
                known: Some((row.content_sha256.clone(), true)),
            },
        });
    }
    let peer: RecallRecord =
        serde_json::from_str(&row.content).map_err(|error| error.to_string())?;
    let (name, kept) = match (found, existing_sha) {
        (Some(_), Some(sha)) if sha == row.content_sha256 => ("unchanged", sha),
        (Some((bank, _)), Some(sha)) if row.parent_sha256.as_deref() == Some(sha.as_str()) => {
            bank.sync_upsert(&row.key, &peer)?;
            ("written", row.content_sha256.clone())
        }
        // Both sides changed the memory: keep both. The version with the larger sha keeps the id
        // and the other moves to `<id>-<sha8>`, so every machine ends with the same two memories
        // whichever applies first.
        (Some((bank, local)), Some(sha)) => {
            if row.content_sha256 > sha {
                bank.sync_upsert(&derived_id(&row.key, &sha), &local)?;
                bank.sync_upsert(&row.key, &peer)?;
                ("kept-both", row.content_sha256.clone())
            } else {
                bank.sync_upsert(&derived_id(&row.key, &row.content_sha256), &peer)?;
                ("kept-both", sha)
            }
        }
        _ => {
            banks.first()?.sync_upsert(&row.key, &peer)?;
            ("written", row.content_sha256.clone())
        }
    };
    Ok(RecallLanding {
        name,
        changed: name != "unchanged",
        holds: Some(kept.clone()),
        known: Some((kept, false)),
    })
}

/// The version `row`'s id holds, and whether `row`'s version is in the banks: as that id, or under
/// the id `kept-both` moved it to.
fn recall_holding(banks: &RecallBanks, row: &SyncRow) -> Result<(Option<String>, bool), String> {
    let holds = banks
        .find(&row.key)?
        .map(|(_, record)| record.to_content())
        .transpose()?
        .map(|text| sha256_hex(&text));
    let contains = if row.deleted {
        holds.is_none()
    } else {
        holds.as_deref() == Some(row.content_sha256.as_str())
            || banks
                .find(&derived_id(&row.key, &row.content_sha256))?
                .is_some()
    };
    Ok((holds, contains))
}

/// The id a concurrently edited memory's other version is kept under: `<id>-<first 8 of sha>`.
fn derived_id(id: &str, sha: &str) -> String {
    let head: String = id.chars().take(MAX_RECALL_ID_CHARS - 9).collect();
    format!("{head}-{}", &sha[..8])
}

/// `mhc memory sync-export`: the rows of `identity` that changed since `since`. A cursor other than
/// the store's current one (missing, older, from another machine or malformed) yields every row.
pub fn export(
    ctx: &SyncContext,
    identity: &str,
    since: Option<&str>,
) -> Result<ExportOutput, String> {
    let store = existing_store(&ctx.root, identity)?;
    let _writer = store.writer_lock("memory-sync-export")?;
    recover(&store)?;
    let mut state = read_state(&store)?.unwrap_or_default();
    let full = since != Some(state.cursor(&ctx.machine).as_str());
    let mut out = ExportOutput {
        identity_key: identity.to_owned(),
        machine: ctx.machine.clone(),
        since: since.map(str::to_owned),
        cursor: String::new(),
        full,
        rows: Vec::new(),
        refused: Vec::new(),
        skipped: Vec::new(),
    };
    let mut current: Vec<(String, Current)> = Vec::new();
    let files = store.committed_files()?;
    let committed: BTreeSet<&str> = files.iter().map(|file| file.path.as_str()).collect();
    let settled = state
        .settle_conflicts(&|path| committed.contains(path) || store.paths.repo.join(path).exists());
    let adopted = crate::adoption::adopted_from(&ctx.root, &store)?;
    for file in &files {
        // A file as this machine seeded it is nobody's memory: exported, it would meet the same
        // file another machine has written in as a conflicting version.
        if !syncable_path(&file.path)
            || (!state.files.contains_key(&file.path)
                && file
                    .content
                    .as_deref()
                    .is_some_and(|text| is_seed(&file.path, text)))
        {
            continue;
        }
        let content = match &file.content {
            None => Current::Oversize,
            Some(_) if file.damaged => Current::NotText,
            Some(text) if looks_like_secret(text) => Current::Secret,
            Some(text) => Current::Content(text.clone()),
        };
        current.push((file.path.clone(), content));
    }
    collect_changes(
        &mut state,
        &mut out,
        RowKind::File,
        current,
        &Scan {
            machine: &ctx.machine,
            tombstone_ok: &|path| !committed.contains(path),
            settled: &settled,
            shared_with: &|path| {
                adopted
                    .get(path)
                    .map(|sources| sources.iter().cloned().collect())
                    .unwrap_or_default()
            },
        },
    );
    // A bank that cannot be read is skipped with a notice; its memories are neither exported nor
    // tombstoned, and the file rows still go out.
    let banks = RecallBanks::open(&ctx.data_dir, &store, false).unwrap_or_else(|error| {
        out.skipped.push(Refusal::new(
            RowKind::Recall,
            "*",
            format!("recall banks: {error}"),
        ));
        RecallBanks { banks: Vec::new() }
    });
    let mut records: BTreeMap<String, RecallRecord> = BTreeMap::new();
    let mut owners = state.recall_banks.clone();
    let mut open: BTreeSet<&str> = BTreeSet::new();
    for (bank, bank_store) in &banks.banks {
        match bank_store.sync_records() {
            Ok(rows) => {
                open.insert(bank.as_str());
                for (id, record) in rows {
                    if let std::collections::btree_map::Entry::Vacant(slot) = records.entry(id) {
                        owners.insert(slot.key().clone(), bank.clone());
                        slot.insert(record);
                    }
                }
            }
            Err(error) => out.skipped.push(Refusal::new(
                RowKind::Recall,
                bank,
                format!("recall bank unreadable: {error}"),
            )),
        }
    }
    let mut current = Vec::new();
    for (id, record) in records {
        let content = if !valid_recall_id(&id) {
            Current::Malformed
        } else if imported_from_elsewhere(identity, &record) {
            Current::Imported
        } else if looks_like_secret(&record.content) {
            Current::Secret
        } else {
            match record.to_content() {
                Ok(text) if text.len() > MAX_CONTENT_BYTES => Current::Oversize,
                Ok(text) => Current::Content(text),
                Err(_) => Current::Malformed,
            }
        };
        current.push((id, content));
    }
    let sharers = bank_sharers(&ctx.root, identity)?;
    // A memory that vanished is a delete only when the bank that held it is still read here: a
    // bank no longer recorded or removed from disk says nothing about its memories.
    let still_read = |id: &str| {
        owners
            .get(id)
            .is_none_or(|bank| open.contains(bank.as_str()))
    };
    collect_changes(
        &mut state,
        &mut out,
        RowKind::Recall,
        current,
        &Scan {
            machine: &ctx.machine,
            tombstone_ok: &still_read,
            settled: &BTreeSet::new(),
            shared_with: &|id| {
                owners
                    .get(id)
                    .and_then(|bank| sharers.get(bank))
                    .cloned()
                    .unwrap_or_default()
            },
        },
    );
    state.recall_banks = owners;
    if !out.rows.is_empty() || full {
        state.generation += 1;
        state.last_export = Some(ExportRecord {
            at: now_iso(),
            cursor: state.cursor(&ctx.machine),
            rows: out.rows.len(),
            full,
        });
        write_state(&store, &state)?;
    }
    out.cursor = state.cursor(&ctx.machine);
    Ok(out)
}

/// The other identities with a store under `root`, by each recall bank they write.
fn bank_sharers(root: &Path, identity: &str) -> Result<BTreeMap<String, Vec<String>>, String> {
    let mut sharers: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for name in identity_names(root)? {
        let store = MemoryStore::new(root, &name);
        if name == identity || !store.paths.repo.join(".git").is_dir() {
            continue;
        }
        // An identity that names no bank writes none.
        for bank in banks_of(&store).unwrap_or_default() {
            sharers.entry(bank).or_default().push(name.clone());
        }
    }
    Ok(sharers)
}

/// Whether `text` is what a new store is seeded with at `path`.
fn is_seed(path: &str, text: &str) -> bool {
    crate::seeds::default_seed_files()
        .into_iter()
        .any(|seed| seed.relative_path == path && seed.content == text)
}

/// How [`collect_changes`] reads one kind of row.
struct Scan<'a> {
    machine: &'a str,
    /// Whether a row that is gone was deleted.
    tombstone_ok: &'a dyn Fn(&str) -> bool,
    /// Rows to export although unchanged, as a new event: a conflict beside them was settled, and
    /// what is here now is the owner's answer to it.
    settled: &'a BTreeSet<String>,
    shared_with: &'a dyn Fn(&str) -> Vec<String>,
}

/// One row as the store holds it now.
enum Current {
    Content(String),
    Secret,
    Oversize,
    NotText,
    Malformed,
    /// Copied by `mhc memory import` from a file of another identity, which syncs on its own.
    Imported,
}

/// Whether `mhc memory import` made this memory from a file that is not `identity`'s own. The import
/// takes every store of the machine into one bank, so the copy says nothing about who may see it.
fn imported_from_elsewhere(identity: &str, record: &RecallRecord) -> bool {
    let path = record
        .metadata
        .as_deref()
        .and_then(|metadata| serde_json::from_str::<Value>(metadata).ok())
        .and_then(|metadata| metadata.get("legacy_path")?.as_str().map(str::to_owned));
    path.is_some_and(|path| {
        path.split_once('/')
            .is_none_or(|(store, _)| store != identity)
    })
}

/// Add the rows of `kind` whose content differs from what was last synced (every row when
/// `out.full`), and a tombstone for each synced row that is gone.
fn collect_changes(
    state: &mut SyncState,
    out: &mut ExportOutput,
    kind: RowKind,
    current: Vec<(String, Current)>,
    scan: &Scan<'_>,
) {
    let machine = scan.machine;
    let merged_of = |state: &SyncState, key: &str| match kind {
        RowKind::File => state.merged.get(key).cloned().unwrap_or_default(),
        RowKind::Recall => Vec::new(),
    };
    let present: BTreeSet<String> = current.iter().map(|(key, _)| key.clone()).collect();
    for (key, content) in current {
        let content = match content {
            Current::Content(content) => content,
            Current::Secret => {
                out.refused
                    .push(Refusal::new(kind, &key, "looks like a secret"));
                continue;
            }
            Current::NotText => {
                let reason = "not UTF-8 text; save the file as UTF-8 to sync it";
                crate::engine::warn(&format!("memory sync: {key} is not sent: {reason}"));
                out.skipped.push(Refusal::new(kind, &key, reason));
                continue;
            }
            Current::Oversize => {
                out.skipped.push(Refusal::new(
                    kind,
                    &key,
                    format!("over {MAX_CONTENT_BYTES} bytes"),
                ));
                continue;
            }
            Current::Malformed => {
                out.skipped
                    .push(Refusal::new(kind, &key, "malformed memory id"));
                continue;
            }
            Current::Imported => {
                out.skipped.push(Refusal::new(
                    kind,
                    &key,
                    "imported from another memory store",
                ));
                continue;
            }
        };
        let sha = sha256_hex(&content);
        let known = state.known(kind).get(&key).cloned();
        let changed = known
            .as_ref()
            .is_none_or(|known| known.deleted || known.sha != sha);
        if !changed && !out.full && !scan.settled.contains(&key) {
            continue;
        }
        let hlc = match (&known, changed || scan.settled.contains(&key)) {
            (Some(known), false) => known.hlc.clone(),
            _ => state.tick(machine),
        };
        let parent = known
            .filter(|known| changed && !known.deleted)
            .map(|known| known.sha);
        state.see(seen_key(kind, &key, &sha, false), &hlc);
        state.known(kind).insert(
            key.clone(),
            Known {
                sha: sha.clone(),
                hlc: hlc.clone(),
                deleted: false,
            },
        );
        out.rows.push(SyncRow {
            merged: merged_of(state, &key),
            shared_with: (scan.shared_with)(&key),
            kind,
            key,
            content,
            content_sha256: sha,
            parent_sha256: parent,
            deleted: false,
            origin_machine: machine.to_owned(),
            hlc,
        });
    }
    // The owner removed a peer's version without ever having committed one here: a delete of it.
    // Not of a seed file that is still here, which is left out of `present`.
    for key in scan
        .settled
        .iter()
        .filter(|key| !present.contains(*key) && (scan.tombstone_ok)(key))
    {
        let last = merged_of(state, key).pop();
        if let (Some(version), None) = (last, state.known(kind).get(key)) {
            let known = Known {
                sha: version.content_sha256,
                hlc: version.hlc,
                deleted: false,
            };
            state.known(kind).insert(key.clone(), known);
        }
    }
    let gone: Vec<(String, Known)> = state
        .known(kind)
        .iter()
        .filter(|(key, _)| !present.contains(*key) && (scan.tombstone_ok)(key))
        .map(|(key, known)| (key.clone(), known.clone()))
        .collect();
    for (key, mut known) in gone {
        if known.deleted && !out.full && !scan.settled.contains(&key) {
            continue;
        }
        if !known.deleted || scan.settled.contains(&key) {
            known.deleted = true;
            known.hlc = state.tick(machine);
            state.see(seen_key(kind, &key, &known.sha, true), &known.hlc);
            state.known(kind).insert(key.clone(), known.clone());
        }
        out.rows.push(SyncRow {
            merged: merged_of(state, &key),
            shared_with: (scan.shared_with)(&key),
            kind,
            key,
            content: String::new(),
            content_sha256: known.sha.clone(),
            parent_sha256: Some(known.sha),
            deleted: true,
            origin_machine: machine.to_owned(),
            hlc: known.hlc,
        });
    }
}

/// The outcome of one applied row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RowOutcome {
    pub kind: RowKind,
    pub key: String,
    pub origin_machine: String,
    /// `written`, `merged`, `removed`, `conflict`, `kept-local`, `unchanged`, `already-applied`,
    /// `own-row`, `tombstoned` or `kept-both` (a memory both sides changed: the other version is kept
    /// under `<id>-<sha8>`).
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conflict_path: Option<String>,
    /// SHA-256 of what this store holds for the key after the row, `null` when it holds nothing.
    pub holds_sha256: Option<String>,
    /// Whether what it holds takes the row's version into account: it is that version, was merged
    /// with it, or came after it. `false`: the version was left out or only kept beside it.
    pub contains: bool,
}

/// What `sync-apply` prints.
#[derive(Clone, Debug, Serialize)]
pub struct ApplyOutput {
    pub identity_key: String,
    pub machine: String,
    /// `applied` (every row applied or already present), `partial` (some refused) or `noop`.
    pub status: String,
    pub rows: usize,
    /// Rows that changed the store (written, merged, removed, conflict copies, recall changes).
    pub applied: usize,
    pub conflicts: Vec<String>,
    pub commits: Vec<String>,
    pub outcomes: Vec<RowOutcome>,
    pub refused: Vec<Refusal>,
    /// Paths an interrupted earlier apply left behind and this run restored.
    pub recovered: Vec<String>,
}

/// Each input row, or why it was refused.
pub type ParsedRows = Vec<Result<SyncRow, Refusal>>;

/// Parse the `sync-apply` input: an export object (`{identity_key?, rows: [...]}`) or a bare row
/// array. Returns the identity key the input names and each row or its refusal.
pub fn parse_input(input: &str) -> Result<(Option<String>, ParsedRows), String> {
    if input.len() > MAX_INPUT_BYTES {
        return Err(format!("input is over {MAX_INPUT_BYTES} bytes"));
    }
    let value: Value =
        serde_json::from_str(input).map_err(|error| format!("input is not JSON: {error}"))?;
    let (identity, rows) = match value {
        Value::Array(rows) => (None, rows),
        Value::Object(mut object) => {
            let identity = match object.remove("identity_key") {
                None | Some(Value::Null) => None,
                Some(Value::String(key)) => Some(key),
                Some(_) => return Err("identity_key must be a string".into()),
            };
            match object.remove("rows") {
                Some(Value::Array(rows)) => (identity, rows),
                _ => return Err("input has no rows array".into()),
            }
        }
        _ => return Err("input must be an object with rows or an array of rows".into()),
    };
    let parsed = rows
        .into_iter()
        .enumerate()
        .map(|(index, raw)| {
            validate_row(raw).map_err(|(kind, key, reason)| Refusal {
                index: Some(index),
                kind,
                key,
                reason,
                permanent: true,
            })
        })
        .collect();
    Ok((identity, parsed))
}

type RowError = (Option<RowKind>, String, String);

fn validate_row(raw: Value) -> Result<SyncRow, RowError> {
    let key = raw
        .get("key")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let kind = match raw.get("kind").and_then(Value::as_str) {
        Some("file") => RowKind::File,
        Some("recall") => RowKind::Recall,
        Some(other) => return Err((None, key, format!("unknown kind {other:?}"))),
        None => return Err((None, key, "missing kind".into())),
    };
    let fail = |reason: String| (Some(kind), key.clone(), reason);
    let row: SyncRow =
        serde_json::from_value(raw).map_err(|error| fail(format!("malformed row: {error}")))?;
    if row.content.len() > MAX_CONTENT_BYTES {
        return Err(fail(format!("content over {MAX_CONTENT_BYTES} bytes")));
    }
    if !valid_sha(&row.content_sha256)
        || row
            .parent_sha256
            .as_deref()
            .is_some_and(|sha| !valid_sha(sha))
    {
        return Err(fail("malformed sha256".into()));
    }
    if !valid_machine(&row.origin_machine) {
        return Err(fail("malformed origin_machine".into()));
    }
    if parse_hlc(&row.hlc).is_none() {
        return Err(fail("malformed hlc".into()));
    }
    if row.deleted {
        if !row.content.is_empty() {
            return Err(fail("a tombstone carries no content".into()));
        }
    } else if sha256_hex(&row.content) != row.content_sha256 {
        return Err(fail("content_sha256 does not match the content".into()));
    }
    match kind {
        RowKind::File if !syncable_path(&row.key) => {
            return Err(fail("path is not synced".into()));
        }
        RowKind::Recall if !valid_recall_id(&row.key) => {
            return Err(fail("malformed memory id".into()));
        }
        RowKind::Recall if !row.deleted => {
            let record: RecallRecord = serde_json::from_str(&row.content)
                .map_err(|error| fail(format!("malformed recall content: {error}")))?;
            if looks_like_secret(&record.content) {
                return Err(fail("looks like a secret".into()));
            }
        }
        _ => {}
    }
    if looks_like_secret(&row.content) {
        return Err(fail("looks like a secret".into()));
    }
    Ok(row)
}

/// The files one interrupted apply was writing: their bytes before and after.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Journal {
    nonce: String,
    files: BTreeMap<String, (Option<String>, Option<String>)>,
}

/// Finish what an apply killed before it removed its journal left behind: when its commit did not
/// land, every journaled file that still holds the bytes it wrote gets its old bytes back and the
/// paths are unstaged. Returns the restored paths. The caller holds the writer lock.
///
/// Every export and apply starts here, so what cannot be undone is reported and left as it is: the
/// file then counts as an uncommitted edit, which nothing overwrites or exports.
fn recover(store: &MemoryStore) -> Result<Vec<String>, String> {
    let path = journal_path(store);
    let Some(bytes) = read_if_there(&path)? else {
        return Ok(Vec::new());
    };
    let mut restored = Vec::new();
    if let Ok(journal) = serde_json::from_slice::<Journal>(&bytes) {
        let trailer = format!("{NONCE_TRAILER} {}", journal.nonce);
        // `--grep` matches a substring; a commit counts only with the exact trailer line.
        let committed = store
            .git_ok(
                &store.paths.repo,
                &["log", "-F", "--grep", &trailer, "--format=%B"],
            )?
            .lines()
            .any(|line| line.trim_end() == trailer);
        if !committed {
            let there = committed_texts(store)?;
            let mut stuck = 0usize;
            for (file, (before, after)) in &journal.files {
                let target = store.paths.repo.join(file);
                let Ok(on_disk) = OnDisk::read(&target) else {
                    stuck += 1;
                    continue;
                };
                // A file whose new bytes are already committed is not this apply's to undo.
                if !on_disk.is(after.as_deref()) || there.text(store, file) == *after {
                    continue;
                }
                let undone = match before {
                    Some(text) => write_atomic(&target, text.as_bytes()).is_ok(),
                    None => std::fs::remove_file(&target).is_ok(),
                };
                if undone {
                    restored.push(file.clone());
                } else {
                    stuck += 1;
                }
            }
            let paths: BTreeSet<&str> = journal.files.keys().map(String::as_str).collect();
            if let Err(error) = store.unstage_paths(&paths) {
                crate::engine::warn(&format!("memory sync: files stay staged: {error}"));
            }
            if stuck > 0 {
                crate::engine::warn(&format!(
                    "memory sync: {stuck} file(s) an interrupted apply wrote could not be restored"
                ));
            }
        }
    }
    // One that stays is read again and finds nothing left to undo.
    if let Err(error) = std::fs::remove_file(&path) {
        crate::engine::warn(&format!("{}: {error}", path.display()));
    }
    if !restored.is_empty() {
        crate::engine::warn(&format!(
            "memory sync: restored {} file(s) an interrupted apply left behind",
            restored.len()
        ));
    }
    Ok(restored)
}

/// The content files at `HEAD`, read in one go: a git process per row takes a large batch past the
/// time its caller gives it.
struct CommittedTexts(BTreeMap<String, Option<String>>);

fn committed_texts(store: &MemoryStore) -> Result<CommittedTexts, String> {
    Ok(CommittedTexts(
        store
            .committed_files()?
            .into_iter()
            .map(|file| (file.path, file.content))
            .collect(),
    ))
}

impl CommittedTexts {
    fn text(&self, store: &MemoryStore, path: &str) -> Option<String> {
        match self.0.get(path)? {
            Some(text) => Some(text.clone()),
            // Over the size that is read with the others.
            None => store.committed_text(path),
        }
    }
}

enum FileAction {
    Write(String, &'static str),
    Remove,
    Conflict,
    /// Leave the file; whether it takes the row's version into account.
    Keep(&'static str, bool),
}

/// How a file row lands on a store whose committed (or already pending) text is `local` and
/// whose working-tree text is `on_disk`.
fn file_action(row: &SyncRow, local: Option<&str>, on_disk: &OnDisk) -> FileAction {
    if row.deleted {
        return match local {
            None => FileAction::Keep("unchanged", true),
            Some(text)
                if sha256_hex(text) == row.content_sha256
                    && (on_disk.is(local) || on_disk.is(None)) =>
            {
                FileAction::Remove
            }
            Some(_) => FileAction::Keep("kept-local", false),
        };
    }
    let peer = row.content.as_str();
    // An uncommitted edit belongs to a live session: never overwrite it.
    if !on_disk.is(local) {
        return if on_disk.is(Some(peer)) {
            // Only what `HEAD` holds is synced: this commits it.
            FileAction::Write(peer.to_owned(), "written")
        } else {
            FileAction::Conflict
        };
    }
    let Some(local) = local else {
        return FileAction::Write(peer.to_owned(), "written");
    };
    if local == peer {
        return FileAction::Keep("unchanged", true);
    }
    if row.parent_sha256.as_deref() == Some(sha256_hex(local).as_str()) {
        return FileAction::Write(peer.to_owned(), "written");
    }
    if is_seed(&row.key, local) {
        return FileAction::Write(peer.to_owned(), "written");
    }
    // The seed of another machine carries nothing this file lacks.
    if is_seed(&row.key, peer) {
        return FileAction::Keep("kept-local", true);
    }
    if is_union_path(&row.key) {
        let merged = union_text(local, peer);
        return if merged == local {
            FileAction::Keep("unchanged", true)
        } else {
            FileAction::Write(merged, "merged")
        };
    }
    FileAction::Conflict
}

/// Whether `path` is a [`conflict_path`] of `key` for `machine`, of any day.
fn is_copy_of(path: &str, key: &str, machine: &str) -> bool {
    path.strip_prefix(key)
        .and_then(|rest| rest.strip_prefix(".sync-conflict-"))
        .and_then(|rest| rest.split_once('-'))
        .and_then(|(_, rest)| rest.strip_prefix(machine))
        .and_then(|rest| rest.strip_suffix(".md"))
        .is_some_and(|number| {
            number.is_empty()
                || number
                    .strip_prefix('-')
                    .is_some_and(|n| n.bytes().all(|byte| byte.is_ascii_digit()))
        })
}

/// Whether the file text `local` takes the file row `row` into account by itself.
fn text_contains(row: &SyncRow, local: Option<&str>) -> bool {
    let Some(local) = local else {
        return row.deleted;
    };
    !row.deleted
        && (local == row.content
            || is_seed(&row.key, &row.content)
            || (is_union_path(&row.key) && union_text(local, &row.content) == local))
}

/// `mhc memory sync-apply`: apply `rows` (from [`parse_input`]) to `identity` under the writer
/// lock, one commit per origin machine.
pub fn apply(ctx: &SyncContext, identity: &str, rows: ParsedRows) -> Result<ApplyOutput, String> {
    let store = existing_store(&ctx.root, identity)?;
    let _writer = store.writer_lock("memory-sync-apply")?;
    let recovered = recover(&store)?;
    let mut state = read_state(&store)?.unwrap_or_default();
    let mut out = ApplyOutput {
        identity_key: identity.to_owned(),
        machine: ctx.machine.clone(),
        status: String::new(),
        rows: rows.len(),
        applied: 0,
        conflicts: Vec::new(),
        commits: Vec::new(),
        outcomes: Vec::new(),
        refused: Vec::new(),
        recovered,
    };
    let mut groups: Vec<(String, Vec<SyncRow>)> = Vec::new();
    for row in rows {
        match row {
            Err(refusal) => out.refused.push(refusal),
            Ok(row) => match groups
                .iter_mut()
                .find(|(machine, _)| *machine == row.origin_machine)
            {
                Some((_, group)) => group.push(row),
                None => groups.push((row.origin_machine.clone(), vec![row])),
            },
        }
    }
    let mut machines = Vec::new();
    let mut committed = committed_texts(&store)?;
    for (machine, mut group) in groups {
        loop {
            let (state_before, out_before) = (state.clone(), out.clone());
            let applied = apply_group(
                &store,
                ctx,
                &machine,
                group.clone(),
                &mut committed,
                &mut state,
                &mut out,
            );
            let blocked = match applied {
                Ok(()) => break,
                Err(ApplyError::Other(error)) => return Err(error),
                Err(ApplyError::Blocked(paths)) => paths,
            };
            // One bad path must not keep the others out: again without its rows.
            (state, out) = (state_before, out_before);
            let (refused, rest): (Vec<SyncRow>, Vec<SyncRow>) =
                group.into_iter().partition(|row| {
                    row.kind == RowKind::File
                        && blocked.iter().any(|path| {
                            path.strip_prefix(&row.key).is_some_and(|rest| {
                                rest.is_empty() || rest.starts_with(".sync-conflict-")
                            })
                        })
                });
            if refused.is_empty() {
                return Err("a file of the memory store cannot be written".to_owned());
            }
            out.refused.extend(refused.iter().map(|row| {
                Refusal::new(
                    RowKind::File,
                    &row.key,
                    "the file cannot be read or written here",
                )
            }));
            group = rest;
        }
        write_state(&store, &state)?;
        machines.push(machine);
    }
    out.status = if !out.refused.is_empty() {
        "partial"
    } else if out.applied > 0 {
        "applied"
    } else {
        "noop"
    }
    .to_owned();
    state.last_apply = Some(ApplyRecord {
        at: now_iso(),
        machines,
        rows: out.rows,
        applied: out.applied,
        refused: out.refused.len(),
        conflicts: out.conflicts.len(),
    });
    write_state(&store, &state)?;
    Ok(out)
}

fn apply_group(
    store: &MemoryStore,
    ctx: &SyncContext,
    machine: &str,
    group: Vec<SyncRow>,
    committed: &mut CommittedTexts,
    state: &mut SyncState,
    out: &mut ApplyOutput,
) -> Result<(), ApplyError> {
    // What this group has written so far, so a later row for the same path sees it.
    let mut pending: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut before: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut known_updates: Vec<(RowKind, String, Known)> = Vec::new();
    let mut seen = Vec::new();
    let mut applied = 0usize;
    let mut recall: Option<Result<RecallBanks, String>> = None;
    let date = jiff::Timestamp::now().strftime("%Y%m%d").to_string();
    for row in group {
        state.observe(&row.hlc);
        let outcome = |name: &str, holds: Option<String>, contains: bool| RowOutcome {
            kind: row.kind,
            key: row.key.clone(),
            origin_machine: row.origin_machine.clone(),
            outcome: name.to_owned(),
            conflict_path: None,
            holds_sha256: holds,
            contains,
        };
        let seen_as = seen_key(row.kind, &row.key, &row.content_sha256, row.deleted);
        let local = match row.kind {
            RowKind::File => match pending.get(&row.key) {
                Some(text) => text.clone(),
                None => committed.text(store, &row.key),
            },
            RowKind::Recall => None,
        };
        if row.kind == RowKind::Recall && recall.is_none() {
            recall = Some(RecallBanks::open(&ctx.data_dir, store, true));
        }
        // Copies of versions this one replaces are out of date, unless the owner wrote in them.
        let mut outdated: Vec<Beside> = Vec::new();
        if row.kind == RowKind::File && !row.deleted {
            let replaced = |beside: &Beside| {
                beside.key == row.key
                    && beside.version.content_sha256 != row.content_sha256
                    && (row.parent_sha256.as_ref() == Some(&beside.version.content_sha256)
                        || row.merged.iter().any(|version| {
                            version.content_sha256 == beside.version.content_sha256
                                && !hlc_newer(&beside.version.hlc, &version.hlc)
                        }))
            };
            for beside in std::mem::take(&mut state.beside) {
                let text = replaced(&beside)
                    .then(|| std::fs::read_to_string(store.paths.repo.join(&beside.path)).ok())
                    .flatten();
                match text {
                    Some(text) if sha256_hex(&text) == beside.version.content_sha256 => {
                        before.entry(beside.path.clone()).or_insert(Some(text));
                        pending.insert(beside.path.clone(), None);
                        outdated.push(beside);
                    }
                    _ => state.beside.push(beside),
                }
            }
        }
        // A version kept beside a file that was deleted since: an edit wins over a delete.
        let returns = row.kind == RowKind::File
            && !row.deleted
            && local.is_none()
            && state.beside.iter().any(|beside| {
                beside.key == row.key && beside.version.content_sha256 == row.content_sha256
            });
        let replayed = !returns
            && state
                .seen
                .get(&seen_as)
                .is_some_and(|at| !hlc_newer(&row.hlc, at));
        let own = row.origin_machine == ctx.machine;
        // The sender knows what this store holds and says the row replaces it, so a version that was
        // seen before (kept beside, replaced since) is taken now. Not over a change made here since
        // the last exchange, which the sender does not know.
        let follows = (own || replayed)
            && row.parent_sha256.is_some()
            && state.known(row.kind).get(&row.key).is_some_and(|known| {
                !known.deleted && Some(&known.sha) == row.parent_sha256.as_ref()
            })
            && match (row.kind, recall.as_ref()) {
                (RowKind::File, _) => {
                    local.as_deref().map(sha256_hex) == row.parent_sha256
                        && (pending.contains_key(&row.key)
                            || OnDisk::read(&store.paths.repo.join(&row.key))
                                .is_ok_and(|on_disk| on_disk.is(local.as_deref())))
                }
                (RowKind::Recall, Some(Ok(banks))) => {
                    recall_holding(banks, &row)?.0 == row.parent_sha256
                }
                (RowKind::Recall, _) => false,
            };
        if (own || replayed) && !follows {
            let (holds, contains) = match (row.kind, recall.as_ref()) {
                (RowKind::File, _) => (
                    local.as_deref().map(sha256_hex),
                    text_contains(&row, local.as_deref()),
                ),
                (RowKind::Recall, Some(Ok(banks))) => recall_holding(banks, &row)?,
                (RowKind::Recall, _) => (None, false),
            };
            // Merged earlier and not exported since, or deleted since.
            let synced = state.known(row.kind).get(&row.key).is_some_and(|known| {
                known.sha == row.content_sha256 && (known.deleted || !row.deleted)
            });
            applied += usize::from(!outdated.is_empty());
            let name = if own { "own-row" } else { "already-applied" };
            out.outcomes.push(outcome(name, holds, contains || synced));
            continue;
        }
        // An edit wins over a delete: only the deleted version itself, no newer than its
        // tombstone, is suppressed, so every arrival order ends in the same store.
        let tombstoned = state.known(row.kind).get(&row.key).is_some_and(|known| {
            known.deleted
                && !row.deleted
                && row.content_sha256 == known.sha
                && !hlc_newer(&row.hlc, &known.hlc)
        });
        if tombstoned {
            let holds = match (row.kind, recall.as_ref()) {
                (RowKind::Recall, Some(Ok(banks))) => recall_holding(banks, &row)?.0,
                _ => local.as_deref().map(sha256_hex),
            };
            seen.push((seen_as, row.hlc.clone()));
            applied += usize::from(!outdated.is_empty());
            out.outcomes.push(outcome("tombstoned", holds, true));
            continue;
        }
        let tombstone = |sha: &str| Known {
            sha: sha.to_owned(),
            hlc: row.hlc.clone(),
            deleted: true,
        };
        let live = |sha: String| Known {
            sha,
            hlc: row.hlc.clone(),
            deleted: false,
        };
        match row.kind {
            RowKind::File => {
                let on_disk = match pending.get(&row.key) {
                    Some(text) => OnDisk::from(text.as_deref()),
                    None => OnDisk::read(&store.paths.repo.join(&row.key))
                        .map_err(|error| blocked(&row.key, &error))?,
                };
                let mut stage = |path: &str, text: Option<String>| {
                    if !before.contains_key(path) {
                        let found = text_if_there(&store.paths.repo.join(path))
                            .map_err(|error| blocked(path, &error))?;
                        before.insert(path.to_owned(), found);
                    }
                    pending.insert(path.to_owned(), text);
                    Ok::<(), ApplyError>(())
                };
                let holds = local.as_deref().map(sha256_hex);
                match file_action(&row, local.as_deref(), &on_disk) {
                    FileAction::Write(text, name) => {
                        let holds = Some(sha256_hex(&text));
                        stage(&row.key, Some(text))?;
                        // Its own text kept beside it has nothing left to resolve.
                        let (taken, open): (Vec<Beside>, Vec<Beside>) =
                            std::mem::take(&mut state.beside)
                                .into_iter()
                                .partition(|beside| {
                                    beside.key == row.key
                                        && beside.version.content_sha256 == row.content_sha256
                                        && std::fs::read_to_string(
                                            store.paths.repo.join(&beside.path),
                                        )
                                        .is_ok_and(|text| text == row.content)
                                });
                        state.beside = open;
                        for beside in taken {
                            stage(&beside.path, None)?;
                        }
                        known_updates.push((
                            RowKind::File,
                            row.key.clone(),
                            live(row.content_sha256.clone()),
                        ));
                        applied += 1;
                        out.outcomes.push(outcome(name, holds, true));
                    }
                    FileAction::Remove => {
                        stage(&row.key, None)?;
                        known_updates.push((
                            RowKind::File,
                            row.key.clone(),
                            tombstone(&row.content_sha256),
                        ));
                        applied += 1;
                        out.outcomes.push(outcome("removed", None, true));
                    }
                    FileAction::Conflict => {
                        let machine_name = safe_form(machine);
                        let path = outdated
                            .iter()
                            .map(|beside| &beside.path)
                            .find(|path| is_copy_of(path, &row.key, &machine_name))
                            .cloned()
                            .unwrap_or_else(|| {
                                conflict_path(
                                    &store.paths.repo,
                                    &row.key,
                                    &date,
                                    &machine_name,
                                    row.content.as_bytes(),
                                )
                            });
                        stage(&path, Some(row.content.clone()))?;
                        applied += 1;
                        out.conflicts.push(path.clone());
                        if !state.conflicts.contains(&path) {
                            state.conflicts.push(path.clone());
                        }
                        let beside = Beside {
                            path: path.clone(),
                            key: row.key.clone(),
                            version: MergedVersion {
                                content_sha256: row.content_sha256.clone(),
                                hlc: row.hlc.clone(),
                            },
                        };
                        state.beside.retain(|other| other.path != beside.path);
                        state.beside.push(beside);
                        state.last_conflict = Some(ConflictRecord {
                            at: now_iso(),
                            path: path.clone(),
                            machine: machine.to_owned(),
                        });
                        crate::engine::warn(&format!(
                            "memory sync: {} changed here and on {machine}; kept the local file and wrote theirs to {path}",
                            row.key
                        ));
                        out.outcomes.push(RowOutcome {
                            conflict_path: Some(path),
                            ..outcome("conflict", holds, false)
                        });
                    }
                    FileAction::Keep(name, contains) => {
                        applied += usize::from(!outdated.is_empty());
                        if name == "unchanged" {
                            let known = if row.deleted {
                                tombstone(&row.content_sha256)
                            } else {
                                live(row.content_sha256.clone())
                            };
                            known_updates.push((RowKind::File, row.key.clone(), known));
                        }
                        out.outcomes.push(outcome(name, holds, contains));
                    }
                }
            }
            RowKind::Recall => {
                // A recall row that cannot land is refused on its own; the group's file rows
                // still commit.
                let result = match recall.as_ref() {
                    Some(Ok(banks)) if banks.banks.is_empty() && !row.deleted => {
                        out.refused.push(
                            Refusal::new(RowKind::Recall, &row.key, RECALL_OFF_GLOBAL).permanent(),
                        );
                        continue;
                    }
                    Some(Ok(banks)) => apply_recall(banks, &row),
                    Some(Err(error)) => Err(error.clone()),
                    None => Err("the recall banks did not open".to_owned()),
                };
                match result {
                    Ok(landed) => {
                        if landed.changed {
                            applied += 1;
                        }
                        out.outcomes.push(outcome(
                            landed.name,
                            landed.holds,
                            landed.known.is_some(),
                        ));
                        if let Some((sha, deleted)) = landed.known {
                            let known = if deleted { tombstone(&sha) } else { live(sha) };
                            known_updates.push((RowKind::Recall, row.key.clone(), known));
                        }
                    }
                    Err(error) => {
                        out.refused
                            .push(Refusal::new(RowKind::Recall, &row.key, error));
                        continue;
                    }
                }
            }
        }
        seen.push((seen_as, row.hlc.clone()));
    }
    if !pending.is_empty() {
        let nonce = crate::random_ids::random_id();
        let journal = Journal {
            nonce: nonce.clone(),
            files: pending
                .iter()
                .map(|(path, after)| {
                    (
                        path.clone(),
                        (before.get(path).cloned().flatten(), after.clone()),
                    )
                })
                .collect(),
        };
        let text = serde_json::to_string(&journal).map_err(|error| error.to_string())?;
        write_atomic(&journal_path(store), text.as_bytes())?;
        let written = write_pending(store, &pending).and_then(|()| {
            let paths: Vec<String> = pending.keys().cloned().collect();
            let message = format!(
                "chore(sync): apply {applied} rows from {machine}\n\n{NONCE_TRAILER} {nonce}"
            );
            Ok(store.commit_paths(&paths, &message)?)
        });
        match written {
            Ok(commit) => {
                out.commits.extend(commit);
                if let Err(error) = std::fs::remove_file(journal_path(store)) {
                    crate::engine::warn(&format!("{}: {error}", journal_path(store).display()));
                }
                for (path, text) in pending {
                    match text {
                        Some(text) => committed.0.insert(path, Some(text)),
                        None => committed.0.remove(&path),
                    };
                }
            }
            Err(error) => {
                if let Err(left) = recover(store) {
                    crate::engine::warn(&format!("memory sync: {left}"));
                }
                return Err(error);
            }
        }
    }
    out.applied += applied;
    for (kind, key, known) in known_updates {
        state.known(kind).insert(key, known);
    }
    for (key, hlc) in seen {
        state.see(key, &hlc);
    }
    Ok(())
}

fn write_pending(
    store: &MemoryStore,
    pending: &BTreeMap<String, Option<String>>,
) -> Result<(), ApplyError> {
    let mut blocked = Vec::new();
    for (path, text) in pending {
        let target = store.paths.repo.join(path);
        let written = match text {
            Some(text) => write_atomic(&target, text.as_bytes()),
            None => match std::fs::remove_file(&target) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    Err(error.to_string())
                }
                _ => Ok(()),
            },
        };
        if let Err(error) = written {
            crate::engine::warn(&format!("memory sync: {}: {error}", target.display()));
            blocked.push(path.clone());
        }
    }
    if blocked.is_empty() {
        Ok(())
    } else {
        Err(ApplyError::Blocked(blocked))
    }
}

/// The rows of `path` are refused: its file cannot be read, so it must not be written over.
fn blocked(path: &str, error: &str) -> ApplyError {
    crate::engine::warn(&format!("memory sync: {error}"));
    ApplyError::Blocked(vec![path.to_owned()])
}

/// Why a group of rows was not applied; nothing of its files is left.
enum ApplyError {
    /// These paths cannot be read or written. The other rows can still land.
    Blocked(Vec<String>),
    Other(String),
}

impl From<String> for ApplyError {
    fn from(error: String) -> Self {
        Self::Other(error)
    }
}

/// One identity `sync-identities` lists.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct IdentityEntry {
    pub identity_key: String,
    pub repo: String,
    pub head: Option<String>,
    /// Empty when this identity's sessions only wrote the shared default bank.
    pub banks: Vec<String>,
    pub bank_paths: Vec<String>,
}

/// What `sync-identities` prints.
#[derive(Clone, Debug, Serialize)]
pub struct IdentitiesOutput {
    pub machine: String,
    /// [`SYNC_CONTRACT`].
    pub sync_contract: u32,
    pub identities: Vec<IdentityEntry>,
    /// Stores that should sync and cannot.
    pub skipped: Vec<SkippedIdentity>,
    /// Stores without any commit, which hold no memory.
    pub empty: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SkippedIdentity {
    pub identity_key: String,
    pub reason: String,
}

/// The identity directories under the memory root, sorted.
fn identity_names(root: &Path) -> Result<Vec<String>, String> {
    let agents = root.join(crate::identity_layout::AGENTS_DIRNAME);
    let mut names: Vec<String> = match std::fs::read_dir(&agents) {
        Ok(entries) => entries
            .filter_map(Result::ok)
            .filter(|entry| entry.path().is_dir())
            .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
            .collect(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(format!("{}: {error}", agents.display())),
    };
    names.sort();
    Ok(names)
}

/// `mhc memory sync-identities`: every store under the memory root with a repository whose
/// `memory.sync.enabled` (per-identity overrides included, default on) is set.
pub fn identities(ctx: &SyncContext, view: &Value) -> Result<IdentitiesOutput, String> {
    let layout = Banks::new(&ctx.data_dir);
    let mut identities = Vec::new();
    let mut skipped = Vec::new();
    let mut empty = 0;
    for name in identity_names(&ctx.root)? {
        let store = MemoryStore::new(&ctx.root, &name);
        // One without any commit holds no memory: there is nothing to sync and nothing wrong.
        if store.paths.repo.join(".git").is_dir() && store.never_committed() {
            empty += 1;
            continue;
        }
        if !store.paths.repo.join(".git").is_dir()
            || !EngineConfig::for_identity(view, &name).flag("/sync/enabled", true)
        {
            continue;
        }
        let Ok(banks) = banks_of(&store) else {
            crate::engine::warn(&format!("memory sync: skipping invalid identity {name:?}"));
            skipped.push(SkippedIdentity {
                identity_key: name,
                reason: "names no recall bank".into(),
            });
            continue;
        };
        let Ok(bank_paths) = banks
            .iter()
            .map(|bank| {
                layout
                    .db_path(bank)
                    .map(|path| path.to_string_lossy().into_owned())
            })
            .collect::<Result<Vec<_>, _>>()
        else {
            crate::engine::warn(&format!(
                "memory sync: skipping identity {name:?} with invalid bank path"
            ));
            skipped.push(SkippedIdentity {
                identity_key: name,
                reason: "invalid recall bank path".into(),
            });
            continue;
        };
        let head = store.head();
        if head.is_none() {
            skipped.push(SkippedIdentity {
                identity_key: name,
                reason: "its repository has no readable commit".into(),
            });
            continue;
        }
        identities.push(IdentityEntry {
            repo: store.paths.repo.to_string_lossy().into_owned(),
            head,
            banks,
            bank_paths,
            identity_key: name,
        });
    }
    Ok(IdentitiesOutput {
        empty,
        machine: ctx.machine.clone(),
        sync_contract: SYNC_CONTRACT,
        identities,
        skipped,
    })
}

/// The sync lines of `mhc memory status` and `/memfs status`: last apply, last conflict and the
/// conflict copies still in the repository.
pub fn status_lines(store: &MemoryStore) -> Vec<String> {
    let (record, state) = match (read_bank_record(store), read_state(store)) {
        (Ok(record), Ok(state)) => (record, state),
        (Err(error), _) | (_, Err(error)) => return vec![format!("Sync: {error}")],
    };
    let mut lines = Vec::new();
    if record.global {
        lines.push(
            if record.banks.is_empty() {
                "Sync: recall memories are not synced: this identity's sessions use global scoping (the shared default bank)"
            } else {
                "Sync: memories written under global scoping (the shared default bank) are not synced"
            }
            .to_owned(),
        );
    }
    let Some(state) = state else {
        lines.push("Sync: not synced yet".to_owned());
        return lines;
    };
    lines.push(match &state.last_apply {
        Some(apply) => format!(
            "Sync: last apply {} — {} of {} rows applied from {}, {} refused, {} conflicts",
            apply.at,
            apply.applied,
            apply.rows,
            if apply.machines.is_empty() {
                "no machine".to_owned()
            } else {
                apply.machines.join(", ")
            },
            apply.refused,
            apply.conflicts
        ),
        None => "Sync: no apply yet".to_owned(),
    });
    if let Some(export) = &state.last_export {
        lines.push(format!(
            "Sync: last export {} — {} rows{}",
            export.at,
            export.rows,
            if export.full { " (full)" } else { "" }
        ));
    }
    if let Some(conflict) = &state.last_conflict {
        lines.push(format!(
            "Sync: last conflict {} from {} at {}",
            conflict.path, conflict.machine, conflict.at
        ));
    }
    let pending: Vec<&String> = state
        .conflicts
        .iter()
        .filter(|path| store.paths.repo.join(path).is_file())
        .collect();
    if pending.is_empty() {
        lines.push("Sync: no pending conflicts".to_owned());
    } else {
        lines.push(format!(
            "Sync: {} pending conflict(s); merge each into its file and delete it:",
            pending.len()
        ));
        lines.extend(pending.iter().map(|path| format!("  {path}")));
    }
    lines
}

#[cfg(test)]
#[path = "sync_port_tests.rs"]
mod tests;
