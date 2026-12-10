//! Owner-memory requests: the supervisor (the human owner's client) teaches, forgets and corrects
//! memory through session-routed `extension_request`s named `memory_receipts`, `memory_forget` and
//! `memory_correct`. They are not tools, so model or worker output can never send one.
//!
//! Behaviour spec: `docs/cleanroom/specs/session-policy.md` §9-§12 (C9). Receipts and suppressions
//! are append-only JSONL stores in the identity's runtime directory; taught items are committed as
//! `system/owner/<receiptId>.md`. A forget is not erasure: git history, these stores and existing
//! transcripts still hold the text.
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::engine::{MemoryStore, now_iso};
use crate::store::sha256_hex;

pub const RECEIPTS_REQUEST: &str = "memory_receipts";
pub const FORGET_REQUEST: &str = "memory_forget";
pub const CORRECT_REQUEST: &str = "memory_correct";
/// The extension request names this module serves (interface fact).
pub const REQUEST_NAMES: [&str; 3] = [RECEIPTS_REQUEST, FORGET_REQUEST, CORRECT_REQUEST];

/// Receipt events, one JSON object per line (on-disk interface fact).
pub const OWNER_RECEIPTS_FILE: &str = "owner-receipts.jsonl";
/// Suppressed lines, one JSON object per line (on-disk interface fact).
pub const SUPPRESSIONS_FILE: &str = "suppressions.jsonl";
/// Where taught items live in the memory repository (interface fact).
pub const OWNER_DIR: &str = "system/owner";
/// The description a forgotten description is replaced with (interface fact).
pub const NEUTRAL_DESCRIPTION: &str = "Memory notes";

/// `errorCode` values of a failed request (interface facts).
pub mod codes {
    pub const INVALID_REQUEST: &str = "invalid_request";
    pub const MEMORY_UNAVAILABLE: &str = "memory_unavailable";
    pub const MEMORY_WRITE_DENIED: &str = "memory_write_denied";
    pub const RECEIPT_NOT_FOUND: &str = "receipt_not_found";
    pub const RECEIPT_CLOSED: &str = "receipt_closed";
    pub const SOURCE_CONFLICT: &str = "source_conflict";
    pub const MEMORY_WRITE_FAILED: &str = "memory_write_failed";
    pub const MEMORY_STORAGE_FAILED: &str = "memory_storage_failed";
    pub const MEMORY_CONTENT_RETAINED: &str = "memory_content_retained";
}

const MAX_ID_CHARS: usize = 512;
const MAX_TEXT_CHARS: usize = 8000;
const MAX_REASON_CHARS: usize = 400;
const DEFAULT_LIST_LIMIT: u64 = 100;
const MAX_LIST_LIMIT: u64 = 1000;
const FORGOTTEN: &str = "forgotten";
const CORRECTED: &str = "corrected";

/// A failed request: its `errorCode` and a sentence for the owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnerError {
    pub code: &'static str,
    pub message: String,
}

impl OwnerError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// The failure the RPC layer turns into `{error, errorCode}`.
    pub fn into_failure(self) -> maho_ext_api::ExtensionFailure {
        maho_ext_api::ExtensionFailure::classified(
            format!("{}: {}", self.code, self.message),
            None,
            Some(self.code.to_owned()),
        )
    }
}

pub fn unavailable(reason: &str) -> OwnerError {
    OwnerError::new(
        codes::MEMORY_UNAVAILABLE,
        format!("memory cannot serve owner requests in this session: {reason}"),
    )
}

fn invalid(message: impl Into<String>) -> OwnerError {
    OwnerError::new(codes::INVALID_REQUEST, message)
}

fn storage(message: impl Into<String>) -> OwnerError {
    OwnerError::new(codes::MEMORY_STORAGE_FAILED, message)
}

fn write_failed(message: impl Into<String>) -> OwnerError {
    OwnerError::new(codes::MEMORY_WRITE_FAILED, message)
}

type Outcome<T> = Result<T, OwnerError>;

/// Trimmed, with every line ending as `\n`.
pub fn canonical_text(raw: &str) -> String {
    raw.replace("\r\n", "\n")
        .replace('\r', "\n")
        .trim()
        .to_owned()
}

fn strip_marker(line: &str) -> Option<&str> {
    if let Some(rest) = line.strip_prefix(['>', '-', '*', '+', '•']) {
        return Some(rest);
    }
    let digits = line.chars().take_while(char::is_ascii_digit).count();
    if digits > 0 {
        let rest = &line[digits..];
        if let Some(after) = rest.strip_prefix(['.', ')'])
            && (after.is_empty() || after.starts_with(char::is_whitespace))
        {
            return Some(after);
        }
    }
    None
}

/// One line in the form suppression compares: list and quote markers and emphasis removed,
/// whitespace collapsed, lowercased, trailing punctuation dropped.
pub fn normalize_line(line: &str) -> String {
    let mut rest = line.trim();
    while let Some(stripped) = strip_marker(rest) {
        rest = stripped.trim_start();
    }
    let plain: String = rest
        .chars()
        .filter(|ch| !matches!(ch, '*' | '_' | '`' | '~'))
        .collect();
    let collapsed = plain
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    collapsed
        .trim_end_matches(['.', ',', ';', ':', '!', '?'])
        .trim_end()
        .to_owned()
}

/// The normalised, non-blank lines of `text`, without repeats.
pub fn normalized_lines(text: &str) -> Vec<String> {
    let mut seen = BTreeSet::new();
    text.lines()
        .map(normalize_line)
        .filter(|line| !line.is_empty() && seen.insert(line.clone()))
        .collect()
}

fn derive_id(prefix: &str, parts: &[&str]) -> String {
    let digest = sha256_hex(&format!(
        "mhc-owner-memory-v1\u{1f}{}",
        parts.join("\u{1f}")
    ));
    format!("{prefix}{}", &digest[..24])
}

fn teach_id(identity: &str, source_id: &str) -> String {
    derive_id("rcpt_", &[identity, "teach", source_id])
}

fn text_close_id(identity: &str, event: &str, source_id: &str) -> String {
    derive_id("rcpt_", &[identity, event, source_id])
}

fn owner_path(receipt_id: &str) -> String {
    format!("{OWNER_DIR}/{receipt_id}.md")
}

fn owner_file(receipt_id: &str, text: &str) -> String {
    format!("---\ndescription: Owner-taught memory {receipt_id}\n---\n{text}\n")
}

fn receipts_file(store: &MemoryStore) -> PathBuf {
    store.paths.runtime.join(OWNER_RECEIPTS_FILE)
}

fn suppressions_file(store: &MemoryStore) -> PathBuf {
    store.paths.runtime.join(SUPPRESSIONS_FILE)
}

fn read_records(path: &Path) -> Result<Vec<Value>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(Value::is_object)
            .collect()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

fn append_record(path: &Path, record: &Value) -> Outcome<()> {
    let written = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
        })
        .and_then(|mut file| file.write_all(format!("{record}\n").as_bytes()));
    written.map_err(|error| storage(format!("{}: {error}", path.display())))
}

fn field(record: &Value, key: &str) -> Option<String> {
    record.get(key).and_then(Value::as_str).map(str::to_owned)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Persisted {
    pub at: String,
    pub commit: Option<String>,
    pub path: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Applied {
    pub session_id: String,
    pub at: String,
    pub commit: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Closed {
    pub event: String,
    pub at: String,
    pub by_source_id: Option<String>,
    pub commit: Option<String>,
    pub replaced_by: Option<String>,
    pub reason: Option<String>,
}

/// One receipt, folded from its events.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Receipt {
    pub receipt_id: String,
    pub accepted: bool,
    pub source_id: Option<String>,
    pub session_id: Option<String>,
    pub text: Option<String>,
    pub text_sha256: Option<String>,
    pub supersedes: Option<String>,
    pub accepted_at: Option<String>,
    pub persisted: Option<Persisted>,
    pub applied: Vec<Applied>,
    pub closed: Option<Closed>,
}

impl Receipt {
    /// The JSON view a response carries.
    pub fn view(&self) -> Value {
        json!({
            "receiptId": self.receipt_id,
            "sourceId": self
                .source_id
                .clone()
                .or_else(|| self.closed.as_ref().and_then(|closed| closed.by_source_id.clone())),
            "sessionId": self.session_id,
            "text": self.text,
            "textSha256": self.text_sha256,
            "supersedes": self.supersedes,
            "acceptedAt": self.accepted_at,
            "persisted": self.persisted.as_ref().map(|persisted| json!({
                "at": persisted.at,
                "commit": persisted.commit,
                "path": persisted.path,
            })),
            "applied": self.applied.iter().map(|applied| json!({
                "sessionId": applied.session_id,
                "at": applied.at,
                "commit": applied.commit,
            })).collect::<Vec<_>>(),
            "closed": self.closed.as_ref().map(|closed| json!({
                "event": closed.event,
                "at": closed.at,
                "bySourceId": closed.by_source_id,
                "commit": closed.commit,
                "replacedBy": closed.replaced_by,
                "reason": closed.reason,
            })),
        })
    }
}

/// Every receipt of an identity, in the order its first event was written. Lookups use stored
/// fields only, so receipts written under another id scheme keep working.
#[derive(Clone, Debug, Default)]
pub struct Ledger {
    pub receipts: Vec<Receipt>,
}

impl Ledger {
    pub fn from_records(records: &[Value]) -> Self {
        let mut order: Vec<String> = Vec::new();
        let mut by_id: BTreeMap<String, Receipt> = BTreeMap::new();
        for record in records {
            let (Some(id), Some(event)) = (field(record, "receiptId"), field(record, "event"))
            else {
                continue;
            };
            let at = field(record, "at").unwrap_or_default();
            let receipt = by_id.entry(id.clone()).or_insert_with(|| {
                order.push(id.clone());
                Receipt {
                    receipt_id: id.clone(),
                    ..Receipt::default()
                }
            });
            match event.as_str() {
                "accepted" if !receipt.accepted => {
                    receipt.accepted = true;
                    receipt.source_id = field(record, "sourceId");
                    receipt.session_id = field(record, "sessionId");
                    receipt.text = field(record, "text");
                    receipt.text_sha256 = field(record, "textSha256");
                    receipt.supersedes = field(record, "supersedes");
                    receipt.accepted_at = Some(at);
                }
                "persisted" if receipt.persisted.is_none() => {
                    receipt.persisted = Some(Persisted {
                        at,
                        commit: field(record, "commit"),
                        path: field(record, "path"),
                    });
                }
                "applied" => receipt.applied.push(Applied {
                    session_id: field(record, "sessionId").unwrap_or_default(),
                    at,
                    commit: field(record, "commit"),
                }),
                FORGOTTEN | CORRECTED if receipt.closed.is_none() => {
                    if receipt.text.is_none() {
                        receipt.text = field(record, "text");
                    }
                    receipt.closed = Some(Closed {
                        event: event.clone(),
                        at,
                        by_source_id: field(record, "sourceId"),
                        commit: field(record, "commit"),
                        replaced_by: field(record, "replacedBy"),
                        reason: field(record, "reason"),
                    });
                }
                _ => {}
            }
        }
        Self {
            receipts: order
                .into_iter()
                .filter_map(|id| by_id.remove(&id))
                .collect(),
        }
    }

    pub fn load(store: &MemoryStore) -> Outcome<Self> {
        read_records(&receipts_file(store))
            .map(|records| Self::from_records(&records))
            .map_err(storage)
    }

    pub fn by_id(&self, receipt_id: &str) -> Option<&Receipt> {
        self.receipts
            .iter()
            .find(|receipt| receipt.receipt_id == receipt_id)
    }

    /// The receipt whose `accepted` line names this source.
    pub fn accepted_by_source(&self, source_id: &str) -> Option<&Receipt> {
        self.receipts
            .iter()
            .find(|receipt| receipt.accepted && receipt.source_id.as_deref() == Some(source_id))
    }

    /// A text-target close (a close line without an `accepted` line) by this event and source.
    pub fn text_close(&self, event: &str, source_id: &str) -> Option<&Receipt> {
        self.receipts.iter().find(|receipt| {
            !receipt.accepted
                && receipt.closed.as_ref().is_some_and(|closed| {
                    closed.event == event && closed.by_source_id.as_deref() == Some(source_id)
                })
        })
    }

    fn by_source(&self, source_id: &str) -> Option<&Receipt> {
        self.accepted_by_source(source_id).or_else(|| {
            self.receipts.iter().find(|receipt| {
                !receipt.accepted
                    && receipt
                        .closed
                        .as_ref()
                        .is_some_and(|closed| closed.by_source_id.as_deref() == Some(source_id))
            })
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ActiveSuppression {
    text: String,
    receipt_id: String,
    kind: String,
}

/// The suppressed lines in force: `forget`/`correct` lines not lifted since.
#[derive(Clone, Debug, Default)]
pub struct Suppressions {
    active: Vec<ActiveSuppression>,
}

impl Suppressions {
    pub fn from_records(records: &[Value]) -> Self {
        let mut active: Vec<ActiveSuppression> = Vec::new();
        for record in records {
            let text = field(record, "text").unwrap_or_default();
            match field(record, "kind").as_deref() {
                Some(kind @ ("forget" | "correct")) if !text.is_empty() => {
                    active.push(ActiveSuppression {
                        text,
                        receipt_id: field(record, "receiptId").unwrap_or_default(),
                        kind: kind.to_owned(),
                    });
                }
                Some("lift") => active.retain(|suppression| suppression.text != text),
                _ => {}
            }
        }
        Self { active }
    }

    /// Re-read the store. A writer that cannot read it must not write unfiltered.
    pub fn load(store: &MemoryStore) -> Result<Self, String> {
        read_records(&suppressions_file(store)).map(|records| Self::from_records(&records))
    }

    pub fn is_empty(&self) -> bool {
        self.active.is_empty()
    }

    /// Whether any line of `text` restates or contains a suppressed line.
    pub fn withholds(&self, text: &str) -> bool {
        !self.is_empty()
            && normalized_lines(text).iter().any(|line| {
                self.active
                    .iter()
                    .any(|suppression| line.contains(suppression.text.as_str()))
            })
    }

    /// `text` without its withheld lines; every other line is kept as it was.
    pub fn strip(&self, text: &str) -> String {
        if self.is_empty() {
            return text.to_owned();
        }
        text.split_inclusive('\n')
            .filter(|line| !self.withholds(line))
            .collect()
    }

    fn records(&self, text: &str, receipt_id: &str, kind: &str) -> bool {
        self.active.iter().any(|suppression| {
            suppression.text == text
                && suppression.receipt_id == receipt_id
                && suppression.kind == kind
        })
    }
}

#[derive(Clone, Copy)]
enum FieldKind {
    Id,
    Text,
    Reason,
    Word,
}

fn string_value(key: &str, value: &Value, kind: FieldKind) -> Outcome<String> {
    let Some(raw) = value.as_str() else {
        return Err(invalid(format!("{key} must be a string")));
    };
    if raw.contains('\0') {
        return Err(invalid(format!("{key} contains a NUL character")));
    }
    let text = canonical_text(raw);
    if text.is_empty() {
        return Err(invalid(format!("{key} is blank")));
    }
    let count = text.chars().count();
    let too_long = |limit: usize| {
        Err(invalid(format!(
            "{key} is {count} characters long; the limit is {limit}"
        )))
    };
    match kind {
        FieldKind::Id if count > MAX_ID_CHARS => return too_long(MAX_ID_CHARS),
        FieldKind::Id if text.chars().any(char::is_control) => {
            return Err(invalid(format!("{key} contains a control character")));
        }
        FieldKind::Text if count > MAX_TEXT_CHARS => return too_long(MAX_TEXT_CHARS),
        FieldKind::Reason if count > MAX_REASON_CHARS => return too_long(MAX_REASON_CHARS),
        _ => {}
    }
    Ok(text)
}

fn optional(map: &Map<String, Value>, key: &str, kind: FieldKind) -> Outcome<Option<String>> {
    map.get(key)
        .map(|value| string_value(key, value, kind))
        .transpose()
}

fn required(map: &Map<String, Value>, key: &str, kind: FieldKind) -> Outcome<String> {
    optional(map, key, kind)?.ok_or_else(|| invalid(format!("{key} is required")))
}

fn only_fields(map: &Map<String, Value>, allowed: &[&str]) -> Outcome<()> {
    match map.keys().find(|key| !allowed.contains(&key.as_str())) {
        Some(key) => Err(invalid(format!("unknown field {key}"))),
        None => Ok(()),
    }
}

fn object(data: Value) -> Outcome<Map<String, Value>> {
    match data {
        Value::Null => Ok(Map::new()),
        Value::Object(map) => Ok(map),
        _ => Err(invalid("data must be a JSON object")),
    }
}

/// What a forget or correct closes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Receipt(String),
    Text(String),
}

fn target(map: &Map<String, Value>) -> Outcome<Target> {
    match (
        optional(map, "receiptId", FieldKind::Id)?,
        optional(map, "text", FieldKind::Text)?,
    ) {
        (Some(id), None) => Ok(Target::Receipt(id)),
        (None, Some(text)) => Ok(Target::Text(text)),
        _ => Err(invalid("give exactly one of receiptId and text")),
    }
}

/// A forget, or the closing half of a correct.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloseRequest {
    pub source_id: String,
    pub target: Target,
    pub reason: Option<String>,
}

fn denied(request: &str) -> OwnerError {
    OwnerError::new(
        codes::MEMORY_WRITE_DENIED,
        format!(
            "{request} would change memory, and this session is recall-only (memory_write=deny)"
        ),
    )
}

/// Serve one owner request against `store`, the identity bound to `session`.
pub fn handle(
    name: &str,
    store: &MemoryStore,
    session: &str,
    write_denied: bool,
    data: Value,
) -> Outcome<Value> {
    let map = object(data)?;
    let mut response = match name {
        RECEIPTS_REQUEST => receipts_request(store, session, write_denied, &map)?,
        FORGET_REQUEST | CORRECT_REQUEST => {
            if write_denied {
                return Err(denied(name));
            }
            let correcting = name == CORRECT_REQUEST;
            let allowed: &[&str] = if correcting {
                &["sourceId", "receiptId", "text", "replacement", "reason"]
            } else {
                &["sourceId", "receiptId", "text", "reason"]
            };
            only_fields(&map, allowed)?;
            let request = CloseRequest {
                source_id: required(&map, "sourceId", FieldKind::Id)?,
                target: target(&map)?,
                reason: optional(&map, "reason", FieldKind::Reason)?,
            };
            if correcting {
                let replacement = required(&map, "replacement", FieldKind::Text)?;
                let corrected = correct(store, session, &request, &replacement)?;
                json!({
                    "corrected": corrected.closed.receipt.view(),
                    "receipt": corrected.taught.receipt.view(),
                    "changed": corrected.closed.changed || corrected.taught.changed,
                    "possibleRestatements": corrected.closed.possible_restatements,
                })
            } else {
                let closed = forget(store, &request)?;
                json!({
                    "receipt": closed.receipt.view(),
                    "changed": closed.changed,
                    "possibleRestatements": closed.possible_restatements,
                })
            }
        }
        other => return Err(invalid(format!("unknown owner memory request {other}"))),
    };
    response["identity"] = json!(store.identity);
    Ok(response)
}

fn receipts_request(
    store: &MemoryStore,
    session: &str,
    write_denied: bool,
    map: &Map<String, Value>,
) -> Outcome<Value> {
    let action = optional(map, "action", FieldKind::Word)?.unwrap_or_else(|| "list".to_owned());
    match action.as_str() {
        "teach" => {
            if write_denied {
                return Err(denied("teach"));
            }
            only_fields(map, &["action", "sourceId", "text"])?;
            let source_id = required(map, "sourceId", FieldKind::Id)?;
            let text = required(map, "text", FieldKind::Text)?;
            if normalized_lines(&text).is_empty() {
                return Err(invalid("text has no non-blank line"));
            }
            let taught = teach(store, session, &source_id, &text, None)?;
            Ok(json!({"receipt": taught.receipt.view(), "changed": taught.changed}))
        }
        "get" => {
            only_fields(map, &["action", "sourceId", "receiptId"])?;
            let ledger = Ledger::load(store)?;
            let found = match (
                optional(map, "sourceId", FieldKind::Id)?,
                optional(map, "receiptId", FieldKind::Id)?,
            ) {
                (Some(source_id), None) => ledger.by_source(&source_id),
                (None, Some(receipt_id)) => ledger.by_id(&receipt_id),
                _ => return Err(invalid("give exactly one of sourceId and receiptId")),
            };
            Ok(json!({"receipt": found.map(Receipt::view)}))
        }
        "list" => {
            only_fields(map, &["action", "limit"])?;
            let limit = match map.get("limit") {
                None => DEFAULT_LIST_LIMIT,
                Some(value) => value
                    .as_u64()
                    .filter(|limit| (1..=MAX_LIST_LIMIT).contains(limit))
                    .ok_or_else(|| {
                        invalid(format!(
                            "limit must be an integer from 1 to {MAX_LIST_LIMIT}"
                        ))
                    })?,
            };
            let ledger = Ledger::load(store)?;
            let keep = usize::try_from(limit).unwrap_or(usize::MAX);
            let skip = ledger.receipts.len().saturating_sub(keep);
            let receipts: Vec<Value> = ledger.receipts[skip..].iter().map(Receipt::view).collect();
            Ok(json!({"receipts": receipts}))
        }
        other => Err(invalid(format!("unknown action {other}"))),
    }
}

/// A teach's receipt, and whether this request wrote anything.
#[derive(Clone, Debug)]
pub struct Taught {
    pub receipt: Receipt,
    pub changed: bool,
}

fn last_commit_of(store: &MemoryStore, path: &str) -> Option<String> {
    store
        .git(&["log", "-1", "--format=%H", "--", path])
        .ok()
        .filter(|output| output.success)
        .map(|output| output.text().trim().to_owned())
        .filter(|sha| !sha.is_empty())
}

fn undo_new_file(store: &MemoryStore, path: &str) {
    let _ignored = store.git(&["reset", "-q", "--", path]);
    if store.committed_text(path).is_some() {
        let _ignored = store.git(&["checkout", "-q", "HEAD", "--", path]);
    } else {
        let _ignored = std::fs::remove_file(store.paths.repo.join(path));
    }
}

/// Store one owner-authored item (`session-policy.md` §10.2). `supersedes` marks a correction's
/// replacement, which never lifts suppressions.
pub fn teach(
    store: &MemoryStore,
    session: &str,
    source_id: &str,
    text: &str,
    supersedes: Option<&str>,
) -> Outcome<Taught> {
    let sha = sha256_hex(text);
    let ledger = Ledger::load(store)?;
    let mut changed = false;
    let receipt_id = match ledger.accepted_by_source(source_id) {
        Some(existing) if existing.text_sha256.as_deref() != Some(sha.as_str()) => {
            return Err(OwnerError::new(
                codes::SOURCE_CONFLICT,
                format!(
                    "source {source_id} already started receipt {} with different text",
                    existing.receipt_id
                ),
            ));
        }
        Some(existing) if existing.closed.is_some() || existing.persisted.is_some() => {
            return Ok(Taught {
                receipt: existing.clone(),
                changed: false,
            });
        }
        Some(existing) => existing.receipt_id.clone(),
        None => {
            let receipt_id = teach_id(&store.identity, source_id);
            let mut record = json!({
                "v": 1,
                "at": now_iso(),
                "receiptId": receipt_id,
                "event": "accepted",
                "sourceId": source_id,
                "sessionId": session,
                "text": text,
                "textSha256": sha,
            });
            if let Some(closed_id) = supersedes {
                record["supersedes"] = json!(closed_id);
            }
            append_record(&receipts_file(store), &record)?;
            changed = true;
            receipt_id
        }
    };
    let _guard = store
        .writer_lock("memory-owner-teach")
        .map_err(write_failed)?;
    let current = Ledger::load(store)?
        .by_id(&receipt_id)
        .cloned()
        .ok_or_else(|| storage(format!("receipt {receipt_id} is missing from the store")))?;
    if current.closed.is_some() || current.persisted.is_some() {
        return Ok(Taught {
            receipt: current,
            changed,
        });
    }
    let path = owner_path(&receipt_id);
    let content = owner_file(&receipt_id, text);
    let commit = if store.committed_text(&path).as_deref() == Some(content.as_str()) {
        last_commit_of(store, &path)
    } else {
        let target = store.paths.repo.join(&path);
        let committed = target
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(&target, &content))
            .map_err(|error| format!("{path}: {error}"))
            .and_then(|()| {
                store.commit_paths(
                    std::slice::from_ref(&path),
                    &format!("memory(owner): record taught item {receipt_id}"),
                )
            });
        match committed {
            Ok(sha) => sha.or_else(|| store.head()),
            Err(error) => {
                undo_new_file(store, &path);
                return Err(write_failed(error));
            }
        }
    };
    if supersedes.is_none() {
        lift(store, &receipt_id, source_id, text)?;
    }
    append_record(
        &receipts_file(store),
        &json!({
            "v": 1,
            "at": now_iso(),
            "receiptId": receipt_id,
            "event": "persisted",
            "commit": commit,
            "path": path,
        }),
    )?;
    let receipt = Ledger::load(store)?
        .by_id(&receipt_id)
        .cloned()
        .ok_or_else(|| storage(format!("receipt {receipt_id} is missing from the store")))?;
    Ok(Taught {
        receipt,
        changed: true,
    })
}

/// After a teach commits, owner-taught lines are no longer suppressed (never the receipt's own
/// closing suppression).
fn lift(store: &MemoryStore, receipt_id: &str, source_id: &str, text: &str) -> Outcome<()> {
    let suppressions = Suppressions::load(store).map_err(storage)?;
    for line in normalized_lines(text) {
        let suppressed = suppressions
            .active
            .iter()
            .any(|suppression| suppression.text == line && suppression.receipt_id != receipt_id);
        if suppressed {
            append_record(
                &suppressions_file(store),
                &json!({
                    "v": 1,
                    "at": now_iso(),
                    "id": derive_id("lift_", &[store.identity.as_str(), receipt_id, line.as_str()]),
                    "kind": "lift",
                    "text": line,
                    "receiptId": receipt_id,
                    "sourceId": source_id,
                }),
            )?;
        }
    }
    Ok(())
}

/// A closed (or already closed) receipt, and the files that may still say the same thing in other
/// words.
#[derive(Clone, Debug)]
pub struct ClosedReceipt {
    pub receipt: Receipt,
    pub changed: bool,
    pub possible_restatements: Vec<String>,
}

/// The edits one removal makes, planned before the first write.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemovalPlan {
    /// Repository path and its new content; `None` deletes the file.
    pub edits: Vec<(String, Option<String>)>,
    /// Files that restate the content (or may) but are never edited.
    pub retained: Vec<String>,
    /// Files that only contain the content inside a longer line.
    pub possible: Vec<String>,
}

fn header_value<'a>(header: &'a str, key: &str) -> Option<&'a str> {
    header.lines().find_map(|line| {
        line.strip_prefix(key)
            .and_then(|rest| rest.strip_prefix(':'))
            .map(|value| value.trim().trim_matches(['"', '\'']))
    })
}

fn render(header: &str, body: &str) -> String {
    if header.is_empty() {
        format!("---\n---\n{body}")
    } else {
        format!("---\n{header}\n---\n{body}")
    }
}

fn tracked_markdown(store: &MemoryStore) -> Outcome<Vec<String>> {
    if store.head().is_none() {
        return Ok(Vec::new());
    }
    let listing = store
        .git_ok(
            &store.paths.repo,
            &["ls-tree", "-r", "-z", "--name-only", "HEAD"],
        )
        .map_err(storage)?;
    Ok(listing
        .split('\0')
        .filter(|path| path.ends_with(".md"))
        .map(str::to_owned)
        .collect())
}

/// Plan the removal of `lines` (normalised) from the tracked Markdown at `HEAD` (§10.3 step 3).
pub fn plan_removal(
    store: &MemoryStore,
    receipt_id: &str,
    lines: &[String],
) -> Outcome<RemovalPlan> {
    let wanted: BTreeSet<&str> = lines.iter().map(String::as_str).collect();
    let restates = |line: &str| wanted.contains(normalize_line(line).as_str());
    let contains = |line: &str| {
        let normalized = normalize_line(line);
        !wanted.contains(normalized.as_str()) && wanted.iter().any(|text| normalized.contains(text))
    };
    let own = owner_path(receipt_id);
    let mut plan = RemovalPlan::default();
    for path in tracked_markdown(store)? {
        if path == own {
            plan.edits.push((path, None));
            continue;
        }
        let bytes = match store.git(&["show", &format!("HEAD:{path}")]) {
            Ok(output) if output.success => output.stdout,
            _ => {
                plan.retained.push(path);
                continue;
            }
        };
        let (text, utf8) = match String::from_utf8(bytes) {
            Ok(text) => (text, true),
            Err(error) => (
                String::from_utf8_lossy(error.as_bytes()).into_owned(),
                false,
            ),
        };
        let parts = crate::frontmatter::split_frontmatter(&text);
        let read_only = parts
            .as_ref()
            .and_then(|(header, _)| header_value(header, "read_only"))
            == Some("true");
        let editable =
            utf8 && parts.is_some() && !read_only && !path.starts_with(&format!("{OWNER_DIR}/"));
        let Some((header, body)) = parts.filter(|_| editable) else {
            if text.lines().any(restates) {
                plan.retained.push(path);
            } else if text.lines().any(contains) {
                plan.possible.push(path);
            }
            continue;
        };
        let new_header = match header_value(&header, "description") {
            Some(description) if restates(description) => header
                .lines()
                .map(|line| {
                    if line.starts_with("description:") {
                        format!("description: {NEUTRAL_DESCRIPTION}")
                    } else {
                        line.to_owned()
                    }
                })
                .collect::<Vec<_>>()
                .join("\n"),
            _ => header.clone(),
        };
        let new_body: String = body
            .split_inclusive('\n')
            .filter(|line| !restates(*line))
            .collect();
        if new_body.lines().any(contains) {
            plan.possible.push(path.clone());
        }
        if new_header != header || new_body != body {
            plan.edits
                .push((path, Some(render(&new_header, &new_body))));
        }
    }
    Ok(plan)
}

/// Write one planned edit: new content, or `None` to delete.
pub type PlanWriter<'a> = &'a mut dyn FnMut(&Path, Option<&str>) -> std::io::Result<()>;

fn write_to_disk(path: &Path, content: Option<&str>) -> std::io::Result<()> {
    match content {
        Some(content) => std::fs::write(path, content),
        None => match std::fs::remove_file(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            outcome => outcome,
        },
    }
}

/// Apply every planned edit and make one commit; on any failure every planned path goes back to
/// `HEAD`, leaving the repository clean (§10.3 step 4).
fn apply_plan(
    store: &MemoryStore,
    plan: &RemovalPlan,
    subject: &str,
    write: PlanWriter<'_>,
) -> Outcome<Option<String>> {
    if plan.edits.is_empty() {
        return Ok(None);
    }
    let paths: Vec<String> = plan.edits.iter().map(|(path, _)| path.clone()).collect();
    let mut failure = None;
    for (path, content) in &plan.edits {
        if let Err(error) = write(&store.paths.repo.join(path), content.as_deref()) {
            failure = Some(format!("{path}: {error}"));
            break;
        }
    }
    let committed = match failure {
        Some(error) => Err(error),
        None => store.commit_paths(&paths, subject),
    };
    match committed {
        Ok(sha) => Ok(sha.or_else(|| store.head())),
        Err(error) => {
            let mut reset = vec!["reset", "-q", "--"];
            reset.extend(paths.iter().map(String::as_str));
            let _ignored = store.git(&reset);
            let mut checkout = vec!["checkout", "-q", "HEAD", "--"];
            checkout.extend(paths.iter().map(String::as_str));
            let _ignored = store.git(&checkout);
            Err(write_failed(error))
        }
    }
}

/// Close a receipt or a text target (§10.3), with `event` `forgotten` or `corrected`.
fn close(
    store: &MemoryStore,
    request: &CloseRequest,
    event: &str,
    replaced_by: Option<&str>,
    write: PlanWriter<'_>,
) -> Outcome<ClosedReceipt> {
    let ledger = Ledger::load(store)?;
    let unchanged = |receipt: &Receipt| ClosedReceipt {
        receipt: receipt.clone(),
        changed: false,
        possible_restatements: Vec::new(),
    };
    let (receipt_id, content, text_target) = match &request.target {
        Target::Receipt(receipt_id) => {
            let Some((receipt, text)) = ledger
                .by_id(receipt_id)
                .filter(|receipt| receipt.accepted)
                .and_then(|receipt| receipt.text.clone().map(|text| (receipt, text)))
            else {
                return Err(OwnerError::new(
                    codes::RECEIPT_NOT_FOUND,
                    format!("no taught receipt {receipt_id}"),
                ));
            };
            if let Some(closed) = &receipt.closed {
                if closed.by_source_id.as_deref() == Some(request.source_id.as_str())
                    || event == FORGOTTEN
                {
                    return Ok(unchanged(receipt));
                }
                return Err(OwnerError::new(
                    codes::RECEIPT_CLOSED,
                    format!(
                        "receipt {receipt_id} was already {} by another source",
                        closed.event
                    ),
                ));
            }
            (receipt_id.clone(), text, false)
        }
        Target::Text(text) => {
            if let Some(receipt) = ledger.text_close(event, &request.source_id) {
                return Ok(unchanged(receipt));
            }
            (
                text_close_id(&store.identity, event, &request.source_id),
                text.clone(),
                true,
            )
        }
    };
    let lines = normalized_lines(&content);
    if lines.is_empty() {
        return Err(invalid("the content has no non-blank line"));
    }
    let _guard = store
        .writer_lock("memory-owner-forget")
        .map_err(write_failed)?;
    let kind = if event == CORRECTED {
        "correct"
    } else {
        "forget"
    };
    let suppressions = Suppressions::load(store).map_err(storage)?;
    for line in &lines {
        if suppressions.records(line, &receipt_id, kind) {
            continue;
        }
        append_record(
            &suppressions_file(store),
            &json!({
                "v": 1,
                "at": now_iso(),
                "id": derive_id("sup_", &[store.identity.as_str(), receipt_id.as_str(), kind, line.as_str()]),
                "kind": kind,
                "text": line,
                "receiptId": receipt_id,
                "sourceId": request.source_id,
            }),
        )?;
    }
    let dirty = store
        .status_in(&store.paths.repo, &[])
        .map_err(write_failed)?;
    if !dirty.is_empty() {
        let paths: Vec<String> = dirty.into_iter().map(|entry| entry.path).collect();
        return Err(write_failed(format!(
            "the memory repository has uncommitted changes: {}",
            paths.join(", ")
        )));
    }
    let plan = plan_removal(store, &receipt_id, &lines)?;
    let verb = if event == CORRECTED {
        "corrected"
    } else {
        "forgotten"
    };
    let commit = apply_plan(
        store,
        &plan,
        &format!("memory(owner): remove {verb} item {receipt_id}"),
        write,
    )?;
    if !plan.retained.is_empty() {
        return Err(OwnerError::new(
            codes::MEMORY_CONTENT_RETAINED,
            format!(
                "these files restate the content but may not be edited, so the receipt stays \
                 open (the suppression is recorded): {}",
                plan.retained.join(", ")
            ),
        ));
    }
    let mut record = json!({
        "v": 1,
        "at": now_iso(),
        "receiptId": receipt_id,
        "event": event,
        "sourceId": request.source_id,
    });
    if let Some(sha) = commit {
        record["commit"] = json!(sha);
    }
    if let Some(reason) = &request.reason {
        record["reason"] = json!(reason);
    }
    if let Some(replacement) = replaced_by {
        record["replacedBy"] = json!(replacement);
    }
    if text_target {
        record["text"] = json!(content);
    }
    append_record(&receipts_file(store), &record)?;
    let receipt = Ledger::load(store)?
        .by_id(&receipt_id)
        .cloned()
        .ok_or_else(|| storage(format!("receipt {receipt_id} is missing from the store")))?;
    Ok(ClosedReceipt {
        receipt,
        changed: true,
        possible_restatements: plan.possible,
    })
}

/// `memory_forget` (§10.3).
pub fn forget(store: &MemoryStore, request: &CloseRequest) -> Outcome<ClosedReceipt> {
    close(store, request, FORGOTTEN, None, &mut write_to_disk)
}

/// `memory_forget` with a custom writer for the planned edits.
pub fn forget_with(
    store: &MemoryStore,
    request: &CloseRequest,
    write: PlanWriter<'_>,
) -> Outcome<ClosedReceipt> {
    close(store, request, FORGOTTEN, None, write)
}

/// The two halves of a correction.
#[derive(Clone, Debug)]
pub struct Corrected {
    pub closed: ClosedReceipt,
    pub taught: Taught,
}

/// `memory_correct` (§10.4): close the target as `corrected`, then teach the replacement.
pub fn correct(
    store: &MemoryStore,
    session: &str,
    request: &CloseRequest,
    replacement: &str,
) -> Outcome<Corrected> {
    let ledger = Ledger::load(store)?;
    let old = match &request.target {
        Target::Receipt(receipt_id) => ledger
            .by_id(receipt_id)
            .filter(|receipt| receipt.accepted)
            .and_then(|receipt| receipt.text.clone())
            .ok_or_else(|| {
                OwnerError::new(
                    codes::RECEIPT_NOT_FOUND,
                    format!("no taught receipt {receipt_id}"),
                )
            })?,
        Target::Text(text) => text.clone(),
    };
    let old_lines: BTreeSet<String> = normalized_lines(&old).into_iter().collect();
    let new_lines = normalized_lines(replacement);
    if new_lines.is_empty() {
        return Err(invalid("replacement has no non-blank line"));
    }
    if new_lines.iter().any(|line| old_lines.contains(line)) {
        return Err(invalid("the replacement restates the content it corrects"));
    }
    let target_id = match &request.target {
        Target::Receipt(receipt_id) => receipt_id.clone(),
        Target::Text(_) => ledger
            .text_close(CORRECTED, &request.source_id)
            .map_or_else(
                || text_close_id(&store.identity, CORRECTED, &request.source_id),
                |receipt| receipt.receipt_id.clone(),
            ),
    };
    let replacement_sha = sha256_hex(replacement);
    let replacement_id = match ledger.accepted_by_source(&request.source_id) {
        Some(existing)
            if existing.supersedes.as_deref() == Some(target_id.as_str())
                && existing.text_sha256.as_deref() == Some(replacement_sha.as_str()) =>
        {
            existing.receipt_id.clone()
        }
        Some(existing) => {
            return Err(OwnerError::new(
                codes::SOURCE_CONFLICT,
                format!(
                    "source {} already names receipt {}, which is not this correction's \
                     replacement",
                    request.source_id, existing.receipt_id
                ),
            ));
        }
        None => teach_id(&store.identity, &request.source_id),
    };
    let closed = close(
        store,
        request,
        CORRECTED,
        Some(&replacement_id),
        &mut write_to_disk,
    )?;
    let taught = teach(
        store,
        session,
        &request.source_id,
        replacement,
        Some(&closed.receipt.receipt_id),
    )?;
    Ok(Corrected { closed, taught })
}

/// Mark every persisted, open receipt whose text reached this session's system prompt (§10.5).
/// It records that the text was sent, not that the model followed it. Returns how many were marked.
pub fn mark_applied(store: &MemoryStore, session: &str, prompt: &str) -> Result<usize, String> {
    let path = receipts_file(store);
    if !path.exists() {
        return Ok(0);
    }
    let ledger = Ledger::from_records(&read_records(&path)?);
    let mut head = None;
    let mut marked = 0;
    for receipt in &ledger.receipts {
        let Some(text) = receipt.text.as_deref().filter(|text| !text.is_empty()) else {
            continue;
        };
        if receipt.persisted.is_none()
            || receipt.closed.is_some()
            || !prompt.contains(text)
            || receipt
                .applied
                .iter()
                .any(|applied| applied.session_id == session)
        {
            continue;
        }
        let commit = head.get_or_insert_with(|| store.head()).clone();
        append_record(
            &path,
            &json!({
                "v": 1,
                "at": now_iso(),
                "receiptId": receipt.receipt_id,
                "event": "applied",
                "sessionId": session,
                "commit": commit,
            }),
        )
        .map_err(|error| error.message)?;
        marked += 1;
    }
    Ok(marked)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(dir: &Path) -> MemoryStore {
        let store = MemoryStore::new(dir, "proj-12345678");
        store.open().expect("open");
        store
    }

    fn commits(store: &MemoryStore) -> usize {
        store
            .git_ok(&store.paths.repo, &["rev-list", "--count", "HEAD"])
            .expect("count")
            .trim()
            .parse()
            .expect("number")
    }

    fn commit_file(store: &MemoryStore, path: &str, content: &str) {
        let target = store.paths.repo.join(path);
        std::fs::create_dir_all(target.parent().expect("parent")).expect("dir");
        std::fs::write(&target, content).expect("write");
        store
            .commit_paths(&[path.to_owned()], "test fixture")
            .expect("commit");
    }

    fn teach_request(source: &str, text: &str) -> Value {
        json!({"action": "teach", "sourceId": source, "text": text})
    }

    fn receipt_id(response: &Value) -> String {
        response["receipt"]["receiptId"]
            .as_str()
            .expect("receipt id")
            .to_owned()
    }

    fn records(path: &Path) -> Vec<Value> {
        read_records(path).expect("records")
    }

    #[test]
    fn o1_teach_commits_the_owner_file_and_persists_the_receipt() {
        // Given a bound session
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        // When the owner teaches an item
        let response = handle(
            RECEIPTS_REQUEST,
            &store,
            "s1",
            false,
            teach_request("s1", "Use host A."),
        )
        .expect("teach");
        // Then the owner file is committed and the receipt is persisted
        let id = receipt_id(&response);
        assert!(id.starts_with("rcpt_") && id.len() == 29, "{id}");
        assert_eq!(response["changed"], true);
        assert_eq!(response["identity"], "proj-12345678");
        let path = format!("system/owner/{id}.md");
        assert_eq!(
            store.committed_text(&path).as_deref(),
            Some(
                format!("---\ndescription: Owner-taught memory {id}\n---\nUse host A.\n").as_str()
            )
        );
        assert_eq!(response["receipt"]["persisted"]["path"], path.as_str());
        let events: Vec<String> = records(&receipts_file(&store))
            .iter()
            .filter_map(|record| field(record, "event"))
            .collect();
        assert_eq!(events, ["accepted", "persisted"]);
        assert_eq!(
            response["receipt"]["textSha256"],
            sha256_hex("Use host A.").as_str()
        );
    }

    #[test]
    fn o2_a_teach_replay_is_idempotent_and_other_text_conflicts() {
        // Given a taught item
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        handle(
            RECEIPTS_REQUEST,
            &store,
            "s1",
            false,
            teach_request("s1", "Use host A."),
        )
        .expect("teach");
        let before = commits(&store);
        // When the same request is replayed
        let replay = handle(
            RECEIPTS_REQUEST,
            &store,
            "s1",
            false,
            teach_request("s1", "Use host A."),
        )
        .expect("replay");
        // Then nothing new is written
        assert_eq!(replay["changed"], false);
        assert_eq!(commits(&store), before);
        // And the same source with other text conflicts
        let conflict = handle(
            RECEIPTS_REQUEST,
            &store,
            "s1",
            false,
            teach_request("s1", "Use host C."),
        )
        .expect_err("conflict");
        assert_eq!(conflict.code, codes::SOURCE_CONFLICT);
    }

    #[test]
    fn o3_an_applied_mark_is_recorded_once_per_session() {
        // Given a taught item
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let response = handle(
            RECEIPTS_REQUEST,
            &store,
            "s1",
            false,
            teach_request("s1", "Use host A."),
        )
        .expect("teach");
        let prompt = "system prompt\n<memory>\nUse host A.\n</memory>";
        // When two turns send a prompt that carries the text
        assert_eq!(mark_applied(&store, "session-x", prompt).expect("mark"), 1);
        assert_eq!(mark_applied(&store, "session-x", prompt).expect("mark"), 0);
        // Then exactly one applied line names the session and the receipt
        let applied: Vec<Value> = records(&receipts_file(&store))
            .into_iter()
            .filter(|record| field(record, "event").as_deref() == Some("applied"))
            .collect();
        assert_eq!(applied.len(), 1);
        assert_eq!(applied[0]["sessionId"], "session-x");
        assert_eq!(applied[0]["receiptId"], receipt_id(&response).as_str());
        // And a prompt without the text marks nothing
        assert_eq!(
            mark_applied(&store, "session-y", "nothing here").expect("mark"),
            0
        );
    }

    #[test]
    fn o4_forget_removes_exact_restatements_and_lists_longer_ones() {
        // Given a taught item and a note that restates it once exactly and once inside a longer line
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let taught = handle(
            RECEIPTS_REQUEST,
            &store,
            "s1",
            false,
            teach_request("s1", "Use host A."),
        )
        .expect("teach");
        let id = receipt_id(&taught);
        commit_file(
            &store,
            "notes/hosts.md",
            "---\ndescription: host notes\n---\n- use host a\nNever use host A.\n",
        );
        let before = commits(&store);
        // When the owner forgets the receipt
        let response = handle(
            FORGET_REQUEST,
            &store,
            "s1",
            false,
            json!({"sourceId": "f1", "receiptId": id}),
        )
        .expect("forget");
        // Then the owner file is gone, the exact line is dropped and the longer one is listed
        assert_eq!(response["changed"], true);
        assert!(
            store
                .committed_text(&format!("system/owner/{id}.md"))
                .is_none()
        );
        assert_eq!(
            store.committed_text("notes/hosts.md").as_deref(),
            Some("---\ndescription: host notes\n---\nNever use host A.\n")
        );
        assert_eq!(response["possibleRestatements"], json!(["notes/hosts.md"]));
        assert_eq!(commits(&store), before + 1);
        assert_eq!(response["receipt"]["closed"]["event"], "forgotten");
        assert_eq!(response["receipt"]["closed"]["bySourceId"], "f1");
        // And a replay of the forget writes nothing
        let replay = handle(
            FORGET_REQUEST,
            &store,
            "s1",
            false,
            json!({"sourceId": "f1", "receiptId": id}),
        )
        .expect("replay");
        assert_eq!(replay["changed"], false);
    }

    #[test]
    fn forget_replaces_a_description_that_restates_the_content() {
        // Given a note whose description restates the forgotten text
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        commit_file(
            &store,
            "notes/deploy.md",
            "---\ndescription: Deploy from host A.\n---\nrollouts are staged\n",
        );
        // When the owner forgets the text directly
        let response = handle(
            FORGET_REQUEST,
            &store,
            "s1",
            false,
            json!({"sourceId": "f9", "text": "Deploy from host A."}),
        )
        .expect("forget");
        // Then the description is neutral and the close carries the text
        assert_eq!(
            store.committed_text("notes/deploy.md").as_deref(),
            Some("---\ndescription: Memory notes\n---\nrollouts are staged\n")
        );
        assert_eq!(response["receipt"]["text"], "Deploy from host A.");
        assert!(response["receipt"]["acceptedAt"].is_null());
    }

    #[test]
    fn o5_a_read_only_restatement_keeps_the_receipt_open() {
        // Given a taught item restated by a read-only file
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let taught = handle(
            RECEIPTS_REQUEST,
            &store,
            "s1",
            false,
            teach_request("s1", "Use host A."),
        )
        .expect("teach");
        let id = receipt_id(&taught);
        commit_file(
            &store,
            "system/pinned.md",
            "---\ndescription: pinned\nread_only: true\n---\nUse host A.\n",
        );
        // When the owner forgets it
        let error = handle(
            FORGET_REQUEST,
            &store,
            "s1",
            false,
            json!({"sourceId": "f1", "receiptId": id}),
        )
        .expect_err("retained");
        // Then the failure names the file, the suppression is recorded and the receipt stays open
        assert_eq!(error.code, codes::MEMORY_CONTENT_RETAINED);
        assert!(
            error.message.contains("system/pinned.md"),
            "{}",
            error.message
        );
        let suppressions = records(&suppressions_file(&store));
        assert!(suppressions.iter().any(|record| {
            record["kind"] == "forget"
                && record["text"] == "use host a"
                && record["id"]
                    .as_str()
                    .is_some_and(|id| id.starts_with("sup_"))
        }));
        let ledger = Ledger::load(&store).expect("ledger");
        assert!(ledger.by_id(&id).expect("receipt").closed.is_none());
    }

    #[test]
    fn o6_a_failed_write_restores_the_repository() {
        // Given a taught item and a second file to edit
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let taught = handle(
            RECEIPTS_REQUEST,
            &store,
            "s1",
            false,
            teach_request("s1", "Use host A."),
        )
        .expect("teach");
        let id = receipt_id(&taught);
        commit_file(
            &store,
            "notes/a.md",
            "---\ndescription: a\n---\nuse host a\nkeep\n",
        );
        commit_file(
            &store,
            "notes/b.md",
            "---\ndescription: b\n---\nuse host a\nkeep\n",
        );
        let before = commits(&store);
        let mut calls = 0;
        let mut faulty = |path: &Path, content: Option<&str>| {
            calls += 1;
            if calls == 2 {
                return Err(std::io::Error::other("injected fault"));
            }
            write_to_disk(path, content)
        };
        // When the second planned write fails
        let error = forget_with(
            &store,
            &CloseRequest {
                source_id: "f1".to_owned(),
                target: Target::Receipt(id.clone()),
                reason: None,
            },
            &mut faulty,
        )
        .expect_err("write failure");
        // Then nothing was committed and the working tree is clean
        assert_eq!(error.code, codes::MEMORY_WRITE_FAILED);
        assert_eq!(commits(&store), before);
        assert!(
            store
                .status_in(&store.paths.repo, &[])
                .expect("status")
                .is_empty()
        );
        assert!(
            Ledger::load(&store)
                .expect("ledger")
                .by_id(&id)
                .expect("receipt")
                .closed
                .is_none()
        );
    }

    #[test]
    fn o7_correct_closes_the_old_receipt_and_persists_its_replacement() {
        // Given a taught item
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let taught = handle(
            RECEIPTS_REQUEST,
            &store,
            "s1",
            false,
            teach_request("s1", "Use host A."),
        )
        .expect("teach");
        let id = receipt_id(&taught);
        // When a replacement equal to the old text is offered, it is refused
        let same = handle(
            CORRECT_REQUEST,
            &store,
            "s1",
            false,
            json!({"sourceId": "c1", "receiptId": id, "replacement": "use host a"}),
        )
        .expect_err("restated replacement");
        assert_eq!(same.code, codes::INVALID_REQUEST);
        // When the owner corrects it
        let response = handle(
            CORRECT_REQUEST,
            &store,
            "s1",
            false,
            json!({"sourceId": "c1", "receiptId": id, "replacement": "Use host B.", "reason": "moved"}),
        )
        .expect("correct");
        // Then the old receipt is corrected and points at the persisted replacement
        let replacement = response["receipt"]["receiptId"]
            .as_str()
            .expect("id")
            .to_owned();
        assert_eq!(response["corrected"]["closed"]["event"], "corrected");
        assert_eq!(
            response["corrected"]["closed"]["replacedBy"],
            replacement.as_str()
        );
        assert_eq!(response["corrected"]["closed"]["reason"], "moved");
        assert_eq!(response["receipt"]["supersedes"], id.as_str());
        assert!(response["receipt"]["persisted"].is_object());
        assert_eq!(response["changed"], true);
        assert!(
            store
                .committed_text(&format!("system/owner/{replacement}.md"))
                .is_some_and(|text| text.contains("Use host B."))
        );
        // And a correction's replacement lifts nothing
        assert!(
            !records(&suppressions_file(&store))
                .iter()
                .any(|record| record["kind"] == "lift")
        );
        // And a replay is idempotent
        let replay = handle(
            CORRECT_REQUEST,
            &store,
            "s1",
            false,
            json!({"sourceId": "c1", "receiptId": id, "replacement": "Use host B."}),
        )
        .expect("replay");
        assert_eq!(replay["changed"], false);
    }

    #[test]
    fn o8_suppressions_withhold_restatements_until_a_teach_lifts_them() {
        // Given a forgotten text
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        handle(
            FORGET_REQUEST,
            &store,
            "s1",
            false,
            json!({"sourceId": "f1", "text": "Use host A."}),
        )
        .expect("forget");
        // When lanes check proposed lines
        let suppressions = Suppressions::load(&store).expect("load");
        // Then a restatement and a longer line containing it are both withheld
        assert!(suppressions.withholds("Use host A."));
        assert!(suppressions.withholds("Use host A on Fridays"));
        assert!(!suppressions.withholds("Use host B."));
        assert_eq!(
            suppressions.strip("[user]\nUse host A.\nship it\n"),
            "[user]\nship it\n"
        );
        // When the owner teaches the same line from a new source
        handle(
            RECEIPTS_REQUEST,
            &store,
            "s1",
            false,
            teach_request("t2", "Use host A."),
        )
        .expect("teach");
        // Then the suppression is lifted
        let lifted = Suppressions::load(&store).expect("load");
        assert!(!lifted.withholds("Use host A."));
        assert!(
            records(&suppressions_file(&store))
                .iter()
                .any(|record| record["kind"] == "lift" && record["text"] == "use host a")
        );
    }

    #[test]
    fn o9_a_recall_only_session_reads_but_never_writes() {
        // Given a taught item and a recall-only session
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let taught = handle(
            RECEIPTS_REQUEST,
            &store,
            "s1",
            false,
            teach_request("s1", "Use host A."),
        )
        .expect("teach");
        let id = receipt_id(&taught);
        // When / Then: the three writers are refused
        for (name, data) in [
            (RECEIPTS_REQUEST, teach_request("s2", "Use host C.")),
            (FORGET_REQUEST, json!({"sourceId": "f1", "receiptId": id})),
            (
                CORRECT_REQUEST,
                json!({"sourceId": "c1", "receiptId": id, "replacement": "Use host B."}),
            ),
        ] {
            let error = handle(name, &store, "s2", true, data).expect_err(name);
            assert_eq!(error.code, codes::MEMORY_WRITE_DENIED, "{name}");
        }
        // And get and list still answer
        let got = handle(
            RECEIPTS_REQUEST,
            &store,
            "s2",
            true,
            json!({"action": "get", "sourceId": "s1"}),
        )
        .expect("get");
        assert_eq!(got["receipt"]["receiptId"], id.as_str());
        let listed = handle(RECEIPTS_REQUEST, &store, "s2", true, Value::Null).expect("list");
        assert_eq!(listed["receipts"].as_array().map(Vec::len), Some(1));
    }

    #[test]
    fn o11_receipts_from_an_older_build_keep_working() {
        // Given a store written by hand with ids no current function derives
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let old_id = "rcpt_0123456789abcdef01234567";
        let text = "Prefer the staging cluster.";
        commit_file(
            &store,
            &format!("system/owner/{old_id}.md"),
            &format!("---\ndescription: Owner-taught memory {old_id}\n---\n{text}\n"),
        );
        let head = store.head().expect("head");
        let file = receipts_file(&store);
        std::fs::create_dir_all(file.parent().expect("parent")).expect("dir");
        std::fs::write(
            &file,
            format!(
                "{}\n{}\n",
                json!({"v": 1, "at": "2026-11-01T10:00:00.000Z", "receiptId": old_id, "event": "accepted", "sourceId": "legacy-1", "sessionId": "old", "text": text, "textSha256": sha256_hex(text)}),
                json!({"v": 1, "at": "2026-11-01T10:00:01.000Z", "receiptId": old_id, "event": "persisted", "commit": head, "path": format!("system/owner/{old_id}.md")}),
            ),
        )
        .expect("fixture");
        // When it is read by source, replayed and forgotten by id
        let got = handle(
            RECEIPTS_REQUEST,
            &store,
            "s1",
            false,
            json!({"action": "get", "sourceId": "legacy-1"}),
        )
        .expect("get");
        let replay = handle(
            RECEIPTS_REQUEST,
            &store,
            "s1",
            false,
            teach_request("legacy-1", text),
        )
        .expect("replay");
        let forgotten = handle(
            FORGET_REQUEST,
            &store,
            "s1",
            false,
            json!({"sourceId": "f1", "receiptId": old_id}),
        )
        .expect("forget");
        // Then each request acts on the stored receipt
        assert_eq!(got["receipt"]["receiptId"], old_id);
        assert_eq!(replay["changed"], false);
        assert_eq!(replay["receipt"]["receiptId"], old_id);
        assert_eq!(forgotten["receipt"]["closed"]["event"], "forgotten");
        assert!(
            store
                .committed_text(&format!("system/owner/{old_id}.md"))
                .is_none()
        );
    }

    #[test]
    fn o12_malformed_requests_are_invalid() {
        // Given a store
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let long_source = "s".repeat(513);
        // When / Then
        for (name, data) in [
            (RECEIPTS_REQUEST, json!({"action": "list", "extra": 1})),
            (RECEIPTS_REQUEST, json!({"action": "list", "limit": 0})),
            (RECEIPTS_REQUEST, json!({"action": "list", "limit": 1001})),
            (
                RECEIPTS_REQUEST,
                json!({"action": "teach", "sourceId": "s", "text": "  \r\n "}),
            ),
            (
                RECEIPTS_REQUEST,
                json!({"action": "teach", "sourceId": long_source, "text": "x"}),
            ),
            (RECEIPTS_REQUEST, json!({"action": "shout"})),
            (
                RECEIPTS_REQUEST,
                json!({"action": "teach", "sourceId": "s", "text": 7}),
            ),
            (
                RECEIPTS_REQUEST,
                json!({"action": "teach", "sourceId": "s", "text": "a\u{0}b"}),
            ),
            (
                FORGET_REQUEST,
                json!({"sourceId": "f", "receiptId": "rcpt_x", "text": "y"}),
            ),
            (FORGET_REQUEST, json!({"sourceId": "f"})),
            (CORRECT_REQUEST, json!({"sourceId": "c", "text": "y"})),
        ] {
            let error =
                handle(name, &store, "s1", false, data.clone()).expect_err(&data.to_string());
            assert_eq!(error.code, codes::INVALID_REQUEST, "{data}");
        }
        // And an unknown receipt is not found
        let missing = handle(
            FORGET_REQUEST,
            &store,
            "s1",
            false,
            json!({"sourceId": "f", "receiptId": "rcpt_missing"}),
        )
        .expect_err("missing");
        assert_eq!(missing.code, codes::RECEIPT_NOT_FOUND);
    }

    #[test]
    fn list_returns_the_newest_receipts_in_chronological_order() {
        // Given three taught items
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        for (source, text) in [
            ("a", "First item."),
            ("b", "Second item."),
            ("c", "Third item."),
        ] {
            handle(
                RECEIPTS_REQUEST,
                &store,
                "s1",
                false,
                teach_request(source, text),
            )
            .expect("teach");
        }
        // When the newest two are listed
        let listed = handle(
            RECEIPTS_REQUEST,
            &store,
            "s1",
            false,
            json!({"action": "list", "limit": 2}),
        )
        .expect("list");
        // Then they come oldest first
        let sources: Vec<&str> = listed["receipts"]
            .as_array()
            .expect("array")
            .iter()
            .filter_map(|receipt| receipt["sourceId"].as_str())
            .collect();
        assert_eq!(sources, ["b", "c"]);
    }

    #[test]
    fn a_failure_carries_its_code_as_the_error_code() {
        let failure = OwnerError::new(codes::RECEIPT_CLOSED, "closed").into_failure();
        assert_eq!(failure.code.as_deref(), Some("receipt_closed"));
        assert!(failure.message.starts_with("receipt_closed: "));
    }

    #[test]
    fn normalisation_ignores_markers_emphasis_case_and_trailing_punctuation() {
        assert_eq!(normalize_line("- **Use**  host A."), "use host a");
        assert_eq!(normalize_line("> 2. use host a!"), "use host a");
        assert_eq!(normalize_line("Never use host A."), "never use host a");
        assert_eq!(normalized_lines("a\n\n- A\nb"), ["a", "b"]);
    }
}
