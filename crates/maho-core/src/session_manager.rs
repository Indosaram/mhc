//! Port of senpi packages/coding-agent/src/core/session-manager.ts.
//!
//! Sessions are append-only JSONL trees. Entries are kept as serde_json::Value so that a file
//! read and re-written is byte-identical (key order preserved, unknown fields kept), which is what
//! makes maho able to read and resume omo/senpi v3 sessions.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value, json};

use crate::config::{app_name, get_agent_dir, get_sessions_dir};
use crate::messages::{
    create_branch_summary_message, create_compaction_summary_message, create_custom_message,
};
use crate::paths::{PathInputOptions, normalize_path, resolve_path};

pub const CURRENT_SESSION_VERSION: i64 = 3;

/// Visitor for [`SessionManager::visit_replay_context_entries`]: receives each selected entry and
/// a function that materializes an entry on demand.
pub type ReplayEntryVisitor<'v> = dyn FnMut(&Value, &dyn Fn(&Value) -> Value) + 'v;

const SESSION_READ_BUFFER_SIZE: usize = 1024 * 1024;
const SESSION_HEADER_READ_BUFFER_SIZE: usize = 4096;
const MAX_SESSION_HEADER_SCAN_BYTES: usize = 1024 * 1024;
use crate::session_discovery::CwdFilter;
use crate::session_resident_store::LOST_RESIDENT_TEXT;

#[derive(Debug, Clone, Default)]
pub struct NewSessionOptions {
    pub id: Option<String>,
    pub parent_session: Option<String>,
    pub forked_from_leaf_id: Option<String>,
    pub spawned_by: Option<crate::session_lifecycle_types::SpawnedBy>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct UsageTotals {
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub cost: f64,
    pub cost_unknown: bool,
    pub latest_cache_hit_rate: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionContext {
    pub messages: Vec<Value>,
    /// senpi `getSessionContextEntryId`: the session entry each projected message came from,
    /// index-aligned with `messages`. A typed side channel, never written into message JSON.
    pub entry_ids: Vec<String>,
    pub thinking_level: String,
    pub thinking_selection: Option<Value>,
    pub configuration_update: Option<Value>,
    pub model: Option<(String, String)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionTreeNode {
    pub entry: Value,
    pub children: Vec<SessionTreeNode>,
    pub label: Option<String>,
    pub label_timestamp: Option<String>,
}

pub fn create_session_id() -> String {
    uuid::Uuid::now_v7().to_string()
}

fn is_valid_session_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    let alnum = |b: u8| b.is_ascii_alphanumeric();
    !bytes.is_empty()
        && alnum(bytes[0])
        && alnum(bytes[bytes.len() - 1])
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'.' || *b == b'_' || *b == b'-')
}

/// The id a session file's name carries (`<timestamp>_<id>.jsonl`), when the name has that shape
/// and the id is valid.
pub fn session_file_name_id(path: &str) -> Option<String> {
    let name = Path::new(path).file_name()?.to_str()?;
    let stem = name.strip_suffix(".jsonl")?;
    // `YYYY-MM-DDTHH-MM-SS-mmmZ_<id>`: a 24-byte timestamp, `_`, then a non-empty id.
    let (timestamp, id) = (stem.get(..24)?, stem.get(25..)?);
    let digits = |range: std::ops::Range<usize>| {
        timestamp
            .get(range)
            .is_some_and(|part| part.bytes().all(|byte| byte.is_ascii_digit()))
    };
    let shaped = digits(0..4)
        && digits(5..7)
        && digits(8..10)
        && digits(11..13)
        && digits(14..16)
        && digits(17..19)
        && digits(20..23)
        && timestamp.as_bytes().get(4) == Some(&b'-')
        && timestamp.as_bytes().get(7) == Some(&b'-')
        && timestamp.as_bytes().get(10) == Some(&b'T')
        && timestamp.as_bytes().get(13) == Some(&b'-')
        && timestamp.as_bytes().get(16) == Some(&b'-')
        && timestamp.as_bytes().get(19) == Some(&b'-')
        && timestamp.as_bytes().get(23) == Some(&b'Z')
        && stem.as_bytes().get(24) == Some(&b'_');
    if !shaped || id.is_empty() {
        return None;
    }
    is_valid_session_id(id).then(|| id.to_owned())
}

/// Opening or creating a session at a path without an explicit id adopts the id its file name carries.
fn with_file_name_id(path: &str, options: Option<NewSessionOptions>) -> Option<NewSessionOptions> {
    if options.as_ref().is_some_and(|options| options.id.is_some()) {
        return options;
    }
    match session_file_name_id(path) {
        Some(id) => Some(NewSessionOptions {
            id: Some(id),
            ..options.unwrap_or_default()
        }),
        None => options,
    }
}

pub fn assert_valid_session_id(id: &str) {
    if !is_valid_session_id(id) {
        panic!(
            "Session id must be non-empty, contain only alphanumeric characters, '-', '_', and '.', and start and end with an alphanumeric character"
        );
    }
}

fn generate_id(exists: impl Fn(&str) -> bool) -> String {
    for _ in 0..100 {
        let id = uuid::Uuid::new_v4().to_string()[..8].to_owned();
        if !exists(&id) {
            return id;
        }
    }
    uuid::Uuid::new_v4().to_string()
}

fn entry_type(entry: &Value) -> &str {
    entry
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn migrate_v1_to_v2(entries: &mut [Value]) {
    let mut ids: HashMap<String, Value> = HashMap::new();
    let mut prev_id: Option<String> = None;
    for index in 0..entries.len() {
        if entry_type(&entries[index]) == "session" {
            entries[index]["version"] = Value::from(2);
            continue;
        }
        let id = generate_id(|candidate| ids.contains_key(candidate));
        ids.insert(id.clone(), Value::Null);
        entries[index]["id"] = Value::from(id.clone());
        match &prev_id {
            Some(previous) => entries[index]["parentId"] = Value::from(previous.clone()),
            None => entries[index]["parentId"] = Value::Null,
        }
        prev_id = Some(id);

        if entry_type(&entries[index]) == "compaction" {
            let first_kept_index = entries[index]
                .get("firstKeptEntryIndex")
                .and_then(Value::as_i64);
            if let Some(first_kept_index) = first_kept_index {
                if let Some(target) = entries.get(first_kept_index as usize)
                    && entry_type(target) != "session"
                {
                    let target_id = target.get("id").cloned().unwrap_or(Value::Null);
                    entries[index]["firstKeptEntryId"] = target_id;
                }
                if let Some(object) = entries[index].as_object_mut() {
                    object.shift_remove("firstKeptEntryIndex");
                }
            }
        }
    }
}

fn migrate_v2_to_v3(entries: &mut [Value]) {
    for entry in entries.iter_mut() {
        if entry_type(entry) == "session" {
            entry["version"] = Value::from(3);
            continue;
        }
        if entry_type(entry) == "message"
            && let Some(message) = entry.get_mut("message")
            && message.get("role").and_then(Value::as_str) == Some("hookMessage")
        {
            message["role"] = Value::from("custom");
        }
    }
}

pub fn migrate_to_current_version(entries: &mut [Value]) -> bool {
    let version = entries
        .iter()
        .find(|entry| entry_type(entry) == "session")
        .and_then(|header| header.get("version").and_then(Value::as_i64))
        .unwrap_or(1);
    if version >= CURRENT_SESSION_VERSION {
        return false;
    }
    if version < 2 {
        migrate_v1_to_v2(entries);
    }
    if version < 3 {
        migrate_v2_to_v3(entries);
    }
    true
}

pub fn migrate_session_entries(entries: &mut [Value]) {
    migrate_to_current_version(entries);
}

pub fn parse_session_entries(content: &str) -> Vec<Value> {
    content
        .trim()
        .split('\n')
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}

/// senpi `compactUpdatesEnabled()` (engine-socket-flag.ts): the `<brand>_ENGINE_SOCKET_COMPACT_UPDATES`
/// rollout flag, explicit `1`/`true` only. Off, no transcript base is captured and no journal byte cache kept.
fn compact_updates_enabled() -> bool {
    matches!(
        crate::brand::env_value(
            "ENGINE_SOCKET_COMPACT_UPDATES",
            &crate::config::current_env()
        )
        .as_deref(),
        Some("1" | "true")
    )
}

pub(crate) fn parse_session_entry_line(line: &str) -> Option<Value> {
    if line.trim().is_empty() {
        return None;
    }
    serde_json::from_str::<Value>(line).ok()
}

pub fn get_latest_compaction_entry(entries: &[Value]) -> Option<Value> {
    entries
        .iter()
        .rev()
        .find(|entry| entry_type(entry) == "compaction")
        .cloned()
}

/// Drops the spare capacity a parse leaves in every object and array; values and key order are unchanged.
fn shrink_json_to_fit(value: &mut Value) {
    match value {
        Value::Array(items) => {
            items.shrink_to_fit();
            items.iter_mut().for_each(shrink_json_to_fit);
        }
        Value::Object(object) => {
            let parsed = std::mem::take(object);
            let mut fitted = serde_json::Map::with_capacity(parsed.len());
            for (key, mut item) in parsed {
                shrink_json_to_fit(&mut item);
                fitted.insert(key, item);
            }
            *object = fitted;
        }
        _ => {}
    }
}

fn build_entry_index(entries: &[Value]) -> HashMap<&str, &Value> {
    let mut index = HashMap::new();
    for entry in entries {
        if let Some(id) = entry.get("id").and_then(Value::as_str) {
            index.insert(id, entry);
        }
    }
    index
}

pub fn build_session_path(entries: &[Value], leaf_id: Option<&str>) -> Vec<Value> {
    session_path_refs(entries, leaf_id)
        .into_iter()
        .cloned()
        .collect()
}

// PERF-DIVERGENCE(senpi session-manager.ts): upstream walks the path once keeping object references; the public Vec<Value> wrappers still clone, but internal context building borrows the path instead of deep-cloning every entry on it (twice). Same entries, same order.
fn session_path_refs<'a>(entries: &'a [Value], leaf_id: Option<&str>) -> Vec<&'a Value> {
    let index = build_entry_index(entries);
    let mut leaf = match leaf_id {
        None => entries.last(),
        Some("") => return Vec::new(),
        Some(id) => index.get(id).copied().or_else(|| entries.last()),
    };
    let mut path = Vec::new();
    let mut visited = std::collections::HashSet::new();
    while let Some(current) = leaf {
        if let Some(id) = current.get("id").and_then(Value::as_str)
            && !visited.insert(id)
        {
            break;
        }
        path.push(current);
        leaf = current
            .get("parentId")
            .and_then(Value::as_str)
            .and_then(|parent| index.get(parent).copied());
    }
    path.reverse();
    path
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ContextSettings {
    pub(crate) thinking_level: String,
    pub(crate) thinking_selection: Option<Value>,
    pub(crate) configuration_update: Option<Value>,
    pub(crate) model: Option<(String, String)>,
}

fn normalize_provider(provider: &str) -> String {
    maho_ai::legacy_provider_ids::normalize_provider_id(provider)
}

fn get_session_context_settings(path: &[&Value]) -> ContextSettings {
    let mut thinking_level = "off".to_owned();
    let mut thinking_selection: Option<Value> = None;
    let mut configuration_update: Option<Value> = None;
    let mut model: Option<(String, String)> = None;
    let mut is_model_selection_explicit = false;
    let mut is_in_fallback_window = false;
    let mut pre_fallback_thinking_level = thinking_level.clone();
    let mut pre_fallback_thinking_selection: Option<Value> = None;

    for entry in path.iter().copied() {
        match entry_type(entry) {
            "thinking_level_change" => {
                thinking_level = entry
                    .get("thinkingLevel")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                thinking_selection = entry.get("thinkingSelection").cloned();
            }
            "configuration_update" => {
                configuration_update = Some(json!({
                    "effort": entry.get("reasoning").and_then(|r| r.get("effort")).cloned().unwrap_or(Value::Null)
                }));
            }
            "model_change" => {
                let reason = entry.get("reason").and_then(Value::as_str);
                match reason {
                    Some("fallback") => {
                        if !is_in_fallback_window {
                            pre_fallback_thinking_level = thinking_level.clone();
                            pre_fallback_thinking_selection = thinking_selection.clone();
                            let original_provider =
                                entry.get("originalProvider").and_then(Value::as_str);
                            let original_model_id =
                                entry.get("originalModelId").and_then(Value::as_str);
                            if let (Some(provider), Some(model_id)) =
                                (original_provider, original_model_id)
                            {
                                model = Some((normalize_provider(provider), model_id.to_owned()));
                                is_model_selection_explicit = true;
                            }
                        }
                        is_in_fallback_window = true;
                    }
                    Some("fallback-revert") => {
                        if is_in_fallback_window {
                            thinking_level = pre_fallback_thinking_level.clone();
                            thinking_selection = pre_fallback_thinking_selection.clone();
                        }
                        is_in_fallback_window = false;
                    }
                    _ => {
                        is_in_fallback_window = false;
                        let provider = entry.get("provider").and_then(Value::as_str);
                        let model_id = entry.get("modelId").and_then(Value::as_str);
                        if let (Some(provider), Some(model_id)) = (provider, model_id) {
                            model = Some((normalize_provider(provider), model_id.to_owned()));
                            is_model_selection_explicit = true;
                        }
                    }
                }
            }
            "message" => {
                let message = entry.get("message");
                let is_assistant = message.and_then(|m| m.get("role")).and_then(Value::as_str)
                    == Some("assistant");
                if is_assistant && !is_in_fallback_window {
                    let provider = message
                        .and_then(|m| m.get("provider"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if is_model_selection_explicit
                        && model.as_ref().map(|(p, _)| p.as_str())
                            == Some(normalize_provider(provider).as_str())
                    {
                        continue;
                    }
                    let model_id = message
                        .and_then(|m| m.get("model"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    model = Some((normalize_provider(provider), model_id.to_owned()));
                    is_model_selection_explicit = false;
                }
            }
            _ => {}
        }
    }

    if is_in_fallback_window {
        thinking_level = pre_fallback_thinking_level;
        thinking_selection = pre_fallback_thinking_selection;
    }

    ContextSettings {
        thinking_level,
        thinking_selection,
        configuration_update,
        model,
    }
}

pub fn session_entry_to_context_messages(entry: &Value) -> Vec<Value> {
    match entry_type(entry) {
        "message" => {
            let Some(message) = entry.get("message") else {
                return Vec::new();
            };
            let role = message
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if matches!(role, "user" | "assistant" | "toolResult")
                && message.get("content").is_none_or(Value::is_null)
            {
                let mut patched = message.clone();
                patched["content"] = Value::Array(Vec::new());
                return vec![patched];
            }
            vec![message.clone()]
        }
        "configuration_update" => vec![json!({
            "role": "configurationUpdate",
            "content": [],
            "effort": entry.get("reasoning").and_then(|r| r.get("effort")).cloned().unwrap_or(Value::Null),
            "timestamp": parse_entry_timestamp(entry),
        })],
        "custom_message" => {
            let content = entry
                .get("content")
                .cloned()
                .unwrap_or_else(|| Value::Array(Vec::new()));
            let timestamp = entry
                .get("timestamp")
                .and_then(Value::as_str)
                .unwrap_or_default();
            vec![create_custom_message(
                entry
                    .get("customType")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                content,
                entry
                    .get("display")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                entry.get("details").cloned(),
                timestamp,
            )]
        }
        "branch_summary" => {
            let summary = entry
                .get("summary")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if summary.is_empty() {
                return Vec::new();
            }
            vec![create_branch_summary_message(
                summary,
                entry
                    .get("fromId")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                entry
                    .get("timestamp")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            )]
        }
        // A compaction projects its pinned first user message (oh-my-openagent#9570), then its summary.
        "compaction" => crate::session_brief::SessionBrief::of_compaction(entry)
            .map(|brief| brief.message)
            .into_iter()
            .chain(std::iter::once(create_compaction_summary_message(
                entry
                    .get("summary")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                entry
                    .get("tokensBefore")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
                entry
                    .get("timestamp")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                entry.get("details").cloned(),
            )))
            .collect(),
        _ => Vec::new(),
    }
}

fn parse_entry_timestamp(entry: &Value) -> i64 {
    entry
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(|timestamp| timestamp.parse::<jiff::Timestamp>().ok())
        .map(|value| value.as_millisecond())
        .unwrap_or(0)
}

pub fn build_context_entries(entries: &[Value], leaf_id: Option<&str>) -> Vec<Value> {
    context_entry_refs(session_path_refs(entries, leaf_id))
        .into_iter()
        .cloned()
        .collect()
}

// PERF-DIVERGENCE(senpi session-manager.ts): upstream selects compaction-aware entries from shared object references; this borrows from the path instead of cloning each selected entry. Same entries, same order.
pub(crate) fn context_entry_refs(path: Vec<&Value>) -> Vec<&Value> {
    let mut compaction: Option<&Value> = None;
    for entry in path.iter().copied() {
        if entry_type(entry) == "compaction" {
            compaction = Some(entry);
        }
    }
    let Some(compaction) = compaction else {
        return path;
    };
    let Some(compaction_index) = path
        .iter()
        .position(|entry| entry.get("id") == compaction.get("id"))
    else {
        return path;
    };
    let first_kept_entry_id = compaction
        .get("firstKeptEntryId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut context_entries = vec![compaction];
    let mut found_first_kept = false;
    for entry in path.iter().copied().take(compaction_index) {
        if entry_type(entry) == "compaction" {
            continue;
        }
        if entry.get("id").and_then(Value::as_str) == Some(first_kept_entry_id) {
            found_first_kept = true;
        }
        if found_first_kept {
            context_entries.push(entry);
        }
    }
    context_entries.extend(path.iter().copied().skip(compaction_index + 1));
    context_entries
}

pub fn build_session_context(entries: &[Value], leaf_id: Option<&str>) -> SessionContext {
    // PERF-DIVERGENCE(senpi session-manager.ts): upstream builds the path once; the previous port built and deep-cloned it twice, this builds it once as references shared by the settings scan and the context-entry selection. Output is identical.
    build_session_context_from_path(session_path_refs(entries, leaf_id), |selected| {
        selected
            .into_iter()
            .map(std::borrow::Cow::Borrowed)
            .collect()
    })
}

/// A compaction whose `omit-unsafe-v1` policy makes `build_session_context_from_path` repair the
/// messages of every entry before it.
fn is_retained_message_checkpoint(entry: &Value) -> bool {
    entry_type(entry) == "compaction"
        && entry
            .get("details")
            .and_then(|details| details.get("retainedMessagePolicy"))
            .and_then(Value::as_str)
            == Some("omit-unsafe-v1")
}

/// `build_session_context` over an already-walked path. The settings scan and the entry selection
/// read only short fields (type, id, parentId, model and thinking fields, firstKeptEntryId, the
/// retention policy), so they run on the path as given; `materialize` turns just the selected
/// context entries into full values, in order.
fn build_session_context_from_path<'a>(
    path: Vec<&'a Value>,
    materialize: impl FnOnce(Vec<&'a Value>) -> Vec<std::borrow::Cow<'a, Value>>,
) -> SessionContext {
    let settings = get_session_context_settings(&path);
    // senpi projectSession: only entries retained by an `omit-unsafe-v1` checkpoint are repaired;
    // later messages keep their normal semantics and the source transcript is never edited.
    let retained_ids: Option<std::collections::HashSet<&str>> = path
        .iter()
        .rposition(|entry| is_retained_message_checkpoint(entry))
        .map(|recovery_index| {
            path[..recovery_index]
                .iter()
                .filter_map(|entry| entry.get("id").and_then(Value::as_str))
                .collect()
        });
    let selected = context_entry_refs(path.clone());
    let mut projected: Vec<(&Value, Vec<Value>)> = selected
        .iter()
        .copied()
        .zip(materialize(selected.clone()))
        .map(|(entry, full)| (entry, session_entry_to_context_messages(&full)))
        .collect();
    if let Some((head, messages)) = projected.first_mut() {
        crate::compaction_reply_language::annotate_compaction_user_language(head, messages, &path);
    }
    let mut retained_messages: Vec<Value> = Vec::new();
    if let Some(retained_ids) = &retained_ids {
        for (entry, messages) in &projected {
            if entry
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| retained_ids.contains(id))
            {
                retained_messages.extend(messages.iter().cloned());
            }
        }
        retained_messages =
            crate::retained_message_projection::project_retained_messages(&retained_messages);
    }
    let mut repaired = retained_messages.into_iter();
    let (entry_ids, messages) = projected
        .into_iter()
        .flat_map(|(entry, messages)| {
            let entry_id = entry
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let is_retained = retained_ids
                .as_ref()
                .is_some_and(|ids| ids.contains(entry_id.as_str()));
            messages
                .into_iter()
                .map(|message| {
                    let message = if is_retained {
                        repaired.next().unwrap_or(message)
                    } else {
                        message
                    };
                    (entry_id.clone(), message)
                })
                .collect::<Vec<_>>()
        })
        .unzip();
    SessionContext {
        messages,
        entry_ids,
        thinking_level: settings.thinking_level,
        thinking_selection: settings.thinking_selection,
        configuration_update: settings.configuration_update,
        model: settings.model,
    }
}

pub fn get_default_session_dir_path(cwd: &str, agent_dir: &str) -> String {
    let options = PathInputOptions::default();
    let resolved_cwd = resolve_path(cwd, cwd, &options);
    let resolved_agent_dir = resolve_path(agent_dir, agent_dir, &options);
    Path::new(&resolved_agent_dir)
        .join("sessions")
        .join(session_dir_name(&resolved_cwd))
        .to_string_lossy()
        .into_owned()
}

/// Most file systems take 255 bytes for one name.
const MAX_SESSION_DIR_NAME_BYTES: usize = 200;

/// senpi's folder name for a cwd. senpi cannot create a name over the file system's limit; mhc shortens
/// an over-long one and tells such cwds apart by a hash.
fn session_dir_name(resolved_cwd: &str) -> String {
    use sha2::{Digest, Sha256};
    let folded = resolved_cwd
        .trim_start_matches(['/', '\\'])
        .replace(['/', '\\', ':'], "-");
    let name = format!("--{folded}--");
    if name.len() <= MAX_SESSION_DIR_NAME_BYTES {
        return name;
    }
    let digest = hex::encode(Sha256::digest(resolved_cwd.as_bytes()));
    let hash = &digest[..16];
    let room = MAX_SESSION_DIR_NAME_BYTES - "---".len() - hash.len() - "--".len();
    let prefix = &folded[..folded.floor_char_boundary(room)];
    format!("--{prefix}-{hash}--")
}

/// Which sessions in `dir` belong to `cwd`, given that `dir` is its session folder.
pub fn session_dir_cwd_filter(cwd: &str, dir: &str) -> CwdFilter {
    session_dir_cwd_filter_with(cwd, dir, &get_agent_dir())
}

fn session_dir_cwd_filter_with(cwd: &str, dir: &str, agent_dir: &str) -> CwdFilter {
    if dir == get_default_session_dir_path(cwd, agent_dir) {
        CwdFilter::own_dir(cwd)
    } else {
        CwdFilter::shared_dir(cwd)
    }
}

pub fn get_default_session_dir(cwd: &str) -> String {
    get_default_session_dir_with(cwd, &get_agent_dir())
}

pub fn get_default_session_dir_with(cwd: &str, agent_dir: &str) -> String {
    let session_dir = get_default_session_dir_path(cwd, agent_dir);
    create_session_dir(&session_dir);
    session_dir
}

/// A folder that cannot be created is reported here, with its path and the reason: later reads and
/// writes only find it missing. The debug log takes it, because the terminal UI may own the screen.
fn create_session_dir(dir: &str) {
    if let Err(message) = try_create_session_dir(dir) {
        crate::hidden_stdout_log::append_debug_note(&message);
    }
}

fn try_create_session_dir(dir: &str) -> Result<(), String> {
    std::fs::create_dir_all(dir)
        .map_err(|error| format!("cannot create session directory {dir}: {error}"))
}

pub fn load_entries_from_file(file_path: &str) -> Vec<Value> {
    load_entries_from_file_prepared(file_path, &mut |_| {})
}

/// `load_entries_from_file` with `prepare` applied to each entry as soon as its line is parsed, so a
/// caller that externalizes large strings never holds the whole parsed history at once.
pub(crate) fn load_entries_from_file_prepared(
    file_path: &str,
    prepare: &mut dyn FnMut(&mut Value),
) -> Vec<Value> {
    let mut entries = Vec::new();
    visit_entries_in_file(file_path, &mut |mut entry| {
        prepare(&mut entry);
        entries.push(entry);
        std::ops::ControlFlow::Continue(())
    });
    entries
}

/// Visits the entries `load_entries_from_file` returns (header first, none when the file does not
/// start with a session header), each parsed only for its own visit, until `visit` breaks.
fn visit_entries_in_file(
    file_path: &str,
    visit: &mut dyn FnMut(Value) -> std::ops::ControlFlow<()>,
) {
    let resolved = normalize_path(file_path, &PathInputOptions::default());
    let Ok(file) = std::fs::File::open(&resolved) else {
        return;
    };
    let mut reader = BufReader::with_capacity(SESSION_READ_BUFFER_SIZE, file);
    let mut header_seen = false;
    let mut buffer: Vec<u8> = Vec::new();
    loop {
        buffer.clear();
        match reader.read_until(b'\n', &mut buffer) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let line = String::from_utf8_lossy(&buffer);
        let Some(entry) = parse_session_entry_line(line.trim_end_matches(['\n', '\r'])) else {
            continue;
        };
        if !header_seen {
            if entry_type(&entry) != "session" || entry.get("id").and_then(Value::as_str).is_none()
            {
                return;
            }
            header_seen = true;
        }
        if visit(entry).is_break() {
            return;
        }
    }
}

enum HeaderProbe {
    Found(Value),
    Invalid,
    Inconclusive,
}

fn probe_session_header(file_path: &str) -> HeaderProbe {
    let Ok(mut file) = std::fs::File::open(file_path) else {
        return HeaderProbe::Invalid;
    };
    let mut scanned = 0usize;
    let mut chunk = vec![0u8; SESSION_HEADER_READ_BUFFER_SIZE];
    let mut pending: Vec<u8> = Vec::new();
    while scanned < MAX_SESSION_HEADER_SCAN_BYTES {
        let read_length = chunk.len().min(MAX_SESSION_HEADER_SCAN_BYTES - scanned);
        let Ok(bytes_read) = file.read(&mut chunk[..read_length]) else {
            return HeaderProbe::Invalid;
        };
        if bytes_read == 0 {
            let line = String::from_utf8_lossy(&pending).into_owned();
            return match header_candidate(&line) {
                Some(Some(header)) => HeaderProbe::Found(header),
                _ => HeaderProbe::Invalid,
            };
        }
        scanned += bytes_read;
        pending.extend_from_slice(&chunk[..bytes_read]);
        while let Some(newline) = pending.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = pending.drain(..=newline).collect();
            let line = String::from_utf8_lossy(&line).into_owned();
            if let Some(candidate) = header_candidate(line.trim_end_matches(['\n', '\r'])) {
                return match candidate {
                    Some(header) => HeaderProbe::Found(header),
                    None => HeaderProbe::Invalid,
                };
            }
        }
    }
    let mut probe = [0u8; 1];
    match file.read(&mut probe) {
        Ok(0) => {
            let line = String::from_utf8_lossy(&pending).into_owned();
            match header_candidate(&line) {
                Some(Some(header)) => HeaderProbe::Found(header),
                _ => HeaderProbe::Invalid,
            }
        }
        Ok(_) => HeaderProbe::Inconclusive,
        Err(_) => HeaderProbe::Invalid,
    }
}

pub fn read_session_header(file_path: &str) -> Option<Value> {
    match probe_session_header(file_path) {
        HeaderProbe::Found(header) => Some(header),
        HeaderProbe::Invalid | HeaderProbe::Inconclusive => None,
    }
}

/// Reads the session header using the bounded 1 MiB probe first, falling back to a streaming
/// line-by-line scan only when the probe is inconclusive (e.g. >1 MiB of leading blank/malformed
/// lines or an oversized header). Stops on the very first parsable record without loading the rest
/// of the file.
pub fn read_session_header_streaming(file_path: &str) -> Option<Value> {
    match probe_session_header(file_path) {
        HeaderProbe::Found(header) => return Some(header),
        HeaderProbe::Invalid => return None,
        HeaderProbe::Inconclusive => {}
    }
    let file = std::fs::File::open(file_path).ok()?;
    let mut reader = BufReader::with_capacity(SESSION_READ_BUFFER_SIZE, file);
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        match reader.read_until(b'\n', &mut buffer) {
            Ok(0) => return None,
            Ok(_) => {
                let line = String::from_utf8_lossy(&buffer);
                if let Some(candidate) = header_candidate(line.trim_end_matches(['\n', '\r'])) {
                    return candidate;
                }
            }
            Err(_) => return None,
        }
    }
}

fn header_candidate(line: &str) -> Option<Option<Value>> {
    if line.trim().is_empty() {
        return None;
    }
    let entry = parse_session_entry_line(line)?;
    if entry_type(&entry) != "session" || entry.get("id").and_then(Value::as_str).is_none() {
        return Some(None);
    }
    Some(Some(entry))
}

pub fn find_most_recent_session(session_dir: &str, cwd: Option<&CwdFilter>) -> Option<String> {
    let resolved_session_dir = normalize_path(session_dir, &PathInputOptions::default());
    let filter = cwd.map(CwdFilter::matcher);
    let entries = std::fs::read_dir(&resolved_session_dir).ok()?;
    let mut candidates: Vec<(std::time::SystemTime, String)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("jsonl") {
            continue;
        }
        let modified = std::fs::metadata(&path)
            .and_then(|metadata| metadata.modified())
            .ok();
        if let Some(modified) = modified {
            candidates.push((modified, path.to_string_lossy().into_owned()));
        }
    }
    candidates.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
    for (_, path_string) in candidates {
        let Some(Some(header)) = header_candidate_file(&path_string) else {
            continue;
        };
        if let Some(filter) = &filter {
            let recorded = header.get("cwd").and_then(Value::as_str);
            if !filter.accepts(recorded.unwrap_or_default()) {
                continue;
            }
        }
        return Some(path_string);
    }
    None
}

fn header_candidate_file(path: &str) -> Option<Option<Value>> {
    read_session_header_streaming(path).map(Some)
}

pub fn resolve_moved_session_path(path: &str) -> String {
    crate::schedule::moved_paths::resolve(path)
}

#[derive(Debug, Clone, Default)]
struct SessionOwnership {
    session_file: Option<String>,
    persisted: bool,
    hold: Option<crate::schedule::runner_lease::SessionHold>,
    hold_error: Option<String>,
    /// Exclusive lock on the session's sidecar lock file; `prune_sessions` skips locked sessions.
    retention_lock: Option<Arc<RetentionLock>>,
    retention_lock_error: Option<String>,
}

/// Exclusive lock on `<session>.jsonl.lock`. The session file itself is never locked: Windows
/// byte-range locks are mandatory and would make other handles' writes to it fail.
#[derive(Debug)]
struct RetentionLock {
    // Held only for its lock; closing it on drop releases the lock.
    _file: std::fs::File,
    path: PathBuf,
}

impl RetentionLock {
    /// Unlinks the sidecar. Only called while this lock is verified to be on the path's current
    /// inode; it is never done on session exit, so a stable inode is what contenders lock.
    /// Not done on non-Unix platforms, where inode identity cannot be verified on stable Rust.
    fn unlink_sidecar(&self) {
        #[cfg(unix)]
        if let Err(error) = std::fs::remove_file(&self.path) {
            crate::hidden_stdout_log::append_debug_note(&format!(
                "session retention: cannot remove {}: {error}",
                self.path.display()
            ));
        }
    }
}

fn retention_lock_path(session_file: &Path) -> PathBuf {
    let mut name = session_file.as_os_str().to_owned();
    name.push(".lock");
    PathBuf::from(name)
}

/// Takes the exclusive lock, then checks the locked handle is still the file at `path`. A lock
/// on an inode that was unlinked (or replaced) after the open protects nothing. `Ok(false)` means
/// the identity no longer matches. On non-Unix platforms sidecars are never unlinked, so the
/// identity cannot change and the check is a no-op.
fn lock_verified(file: &std::fs::File, path: &Path) -> std::io::Result<bool> {
    #[cfg(not(unix))]
    let _ = path;
    file.try_lock().map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            "session lock is held by another process",
        ),
        std::fs::TryLockError::Error(error) => error,
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let locked = file.metadata()?;
        Ok(match std::fs::metadata(path) {
            Ok(current) => locked.dev() == current.dev() && locked.ino() == current.ino(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(error),
        })
    }
    #[cfg(not(unix))]
    Ok(true)
}

/// Opens (creating if needed) the sidecar lock file and takes a verified exclusive lock on it,
/// retrying once when the sidecar was replaced between open and lock. A second mismatch is
/// reported as `WouldBlock` so callers skip the session.
fn open_retention_lock(session_file: &Path) -> std::io::Result<RetentionLock> {
    let path = retention_lock_path(session_file);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    for _ in 0..2 {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        if lock_verified(&file, &path)? {
            return Ok(RetentionLock { _file: file, path });
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::WouldBlock,
        "session lock file keeps being replaced",
    ))
}

#[derive(Debug)]
struct SessionWriterToken(Arc<Mutex<SessionOwnership>>);

impl crate::session_write_reservation::SessionWriterOwner for SessionWriterToken {
    fn get_session_file(&self) -> Option<String> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .session_file
            .clone()
    }

    fn is_persisted(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .persisted
    }
}

/// Lazily materialized non-header entries shared by every reader until the next mutation of
/// `file_entries`. A clone starts empty so clones never share a stale view.
#[derive(Debug, Default)]
struct EntriesCache(Mutex<Option<Arc<Vec<Value>>>>);

impl Clone for EntriesCache {
    fn clone(&self) -> Self {
        Self::default()
    }
}

#[derive(Clone)]
struct SessionManagerProjectionHooks {
    write_fence: Arc<Mutex<crate::session_write_fence::SessionWriteFence>>,
    ownership: Arc<Mutex<SessionOwnership>>,
    pending_capture: Arc<Mutex<Option<ProjectionCapture>>>,
    captures_transcript_base: bool,
}

struct ProjectionCapture {
    path: String,
    identity: Option<crate::session_file_identity::FileIdentity>,
    contents: Option<String>,
}

impl crate::session_store::durable_binding::ProjectionHooks for SessionManagerProjectionHooks {
    fn before_write(&self, path: &str) -> Result<(), String> {
        if self
            .ownership
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .session_file
            .as_deref()
            != Some(path)
        {
            return Err("session no longer owns this projection path".to_owned());
        }
        self.write_fence
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .assert_owned(path)
            .map_err(|e| e.to_string())?;
        crate::session_write_reservation::reserve_session_write(path);
        Ok(())
    }

    fn after_replace(
        &self,
        path: &str,
        identity: Option<crate::session_file_identity::FileIdentity>,
    ) {
        if self.captures_transcript_base {
            *self
                .pending_capture
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ProjectionCapture {
                path: path.to_owned(),
                identity,
                contents: None,
            });
        }
    }

    fn after_replace_with_contents(
        &self,
        path: &str,
        identity: Option<crate::session_file_identity::FileIdentity>,
        contents: &str,
    ) {
        if self.captures_transcript_base {
            *self
                .pending_capture
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ProjectionCapture {
                path: path.to_owned(),
                identity,
                contents: Some(contents.to_owned()),
            });
        }
    }
}

#[derive(Clone)]
pub struct SessionManager {
    session_id: String,
    session_file: Option<String>,
    session_dir: String,
    /// Set by `adopt_home_session_dir` when the open session lives in another app's store.
    home_session_dir: Option<String>,
    cwd: String,
    persist: bool,
    flushed: bool,
    /// The file `persist_header_now` created in this process; only it may be discarded on close (senpi#3263).
    owned_header_file: Option<String>,
    file_entries: Vec<Value>,
    entries_cache: EntriesCache,
    by_id: HashMap<String, usize>,
    labels_by_id: HashMap<String, String>,
    label_timestamps_by_id: HashMap<String, String>,
    leaf_id: Option<String>,
    session_name_cache: Option<String>,
    archived_cache: bool,
    settled_cache: crate::session_settled::SessionSettled,
    usage_totals: UsageTotals,
    ownership: Arc<Mutex<SessionOwnership>>,
    writer_token: Arc<SessionWriterToken>,
    resident_store: crate::session_resident_store::ResidentStringStore,
    resident_blobs_dir: Arc<Mutex<Option<String>>>,
    call_keys: crate::session_file_call_keys::SessionFileCallKeys,
    durable: Option<Arc<crate::session_store::durable_binding::DurableSessionBinding>>,
    pending_projection_capture: Arc<Mutex<Option<ProjectionCapture>>>,
    bind_pending: bool,
    bind_raced: bool,
    projection_warning_listeners:
        Arc<Mutex<Vec<crate::session_store::durable_binding::ProjectionWarnCallback>>>,
    mirror_trimmed: bool,
    /// senpi `fullEntryCount`: non-header entries in the full history, kept across mirror trims.
    full_entry_count: usize,
    /// `full_entry_count` at the latest mirror trim: entries before it may be missing from the mirror.
    trimmed_entry_count: usize,
    /// Refuses writes by a presumed-done owner whose fence another process advanced (senpi#3652).
    write_fence: Arc<Mutex<crate::session_write_fence::SessionWriteFence>>,
    /// Bumped whenever the history is replaced (not on append or mirror trim); keys `reduce_history`'s memo.
    history_generation: u64,
    /// The mirror's last `full_entry_count - verbatim_from_count` entries are the history's own tail, in order.
    verbatim_from_count: usize,
    history_reductions: crate::session_history_reduce::HistoryReductions,
    last_write_error: Option<String>,
    /// The session file whose disappearance was reported as unsaved, so a file that stays missing is reported once,
    /// not on every append.
    unsaved_missing_file: Option<String>,
    /// Set when an append to the flushed file failed and may have left a partial last line.
    tail_may_be_torn: bool,
    /// Why the tail may be torn, for the notice the person gets when it is set aside.
    torn_tail_cause: crate::session_write_recovery::SessionRecoveryCause,
    pending_recoveries: Vec<crate::session_write_recovery::SessionRecovery>,
    recovery_listener: Option<RecoveryListener>,
    /// The persisted base of the last load or rewrite, and how many history entries it holds (R3.C1.1).
    transcript_file: crate::session_transcript_file::TranscriptFile,
    transcript_journal: Option<crate::session_transcript_journal::TranscriptJournal>,
    captures_transcript_base: bool,
}

impl std::fmt::Debug for SessionManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionManager")
            .field("session_id", &self.session_id)
            .field("session_file", &self.session_file)
            .field("cwd", &self.cwd)
            .field("persist", &self.persist)
            .finish_non_exhaustive()
    }
}

/// Receives each repair of a session file once (senpi `onRecovery`).
#[derive(Clone)]
pub struct RecoveryListener(
    pub Arc<dyn Fn(&crate::session_write_recovery::SessionRecovery) + Send + Sync>,
);

impl std::fmt::Debug for RecoveryListener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RecoveryListener")
    }
}

/// senpi `isDisposableEntry`: setup entries, startup bookkeeping and engine lifecycle bookkeeping.
fn is_disposable_entry(entry: &Value) -> bool {
    let kind = entry_type(entry);
    if kind == "custom" {
        return entry.get("startupBookkeeping").and_then(Value::as_bool) == Some(true)
            || matches!(
                entry.get("customType").and_then(Value::as_str),
                Some("session-lifecycle" | "work-custody" | "child-lifecycle")
            );
    }
    matches!(
        kind,
        "session"
            | "model_change"
            | "model_change_rejected"
            | "thinking_level_change"
            | "configuration_update"
            | "label"
    )
}

/// senpi `isConversationEntry`: a user or assistant message.
fn is_conversation_entry(entry: &Value) -> bool {
    entry_type(entry) == "message"
        && matches!(
            entry
                .get("message")
                .and_then(|message| message.get("role"))
                .and_then(Value::as_str),
            Some("user" | "assistant")
        )
}

impl SessionManager {
    /// senpi's private constructor up to the session-file step: callers then load a file
    /// (`set_session_file`, which can refuse a corrupt one) or start a new session.
    fn build(cwd: &str, session_dir: &str, persist: bool) -> Self {
        let ownership = Arc::new(Mutex::new(SessionOwnership {
            session_file: None,
            persisted: persist,
            ..Default::default()
        }));
        let writer_token = Arc::new(SessionWriterToken(Arc::clone(&ownership)));
        // Lazily resolved: the session id only exists once the header loads or new_session() runs.
        // Unpersisted sessions disable eviction entirely - dropping strings with no backing would lose them.
        let resident_blobs_dir: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let provider_slot = Arc::clone(&resident_blobs_dir);
        let resident_store = crate::session_resident_store::ResidentStringStore::new(
            crate::session_resident_store::ResidentStringStoreOptions {
                blobs_dir: Some(Arc::new(move || {
                    provider_slot
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone()
                })),
                ..Default::default()
            },
        );
        let manager = Self {
            last_write_error: None,
            unsaved_missing_file: None,
            tail_may_be_torn: false,
            torn_tail_cause: crate::session_write_recovery::SessionRecoveryCause::Unknown,
            pending_recoveries: Vec::new(),
            recovery_listener: None,
            transcript_file: crate::session_transcript_file::TranscriptFile::default(),
            transcript_journal: None,
            captures_transcript_base: compact_updates_enabled(),
            session_id: String::new(),
            session_file: None,
            session_dir: normalize_path(session_dir, &PathInputOptions::default()),
            home_session_dir: None,
            cwd: resolve_path(cwd, cwd, &PathInputOptions::default()),
            persist,
            flushed: false,
            owned_header_file: None,
            file_entries: Vec::new(),
            entries_cache: EntriesCache::default(),
            by_id: HashMap::new(),
            labels_by_id: HashMap::new(),
            label_timestamps_by_id: HashMap::new(),
            leaf_id: None,
            session_name_cache: None,
            archived_cache: false,
            settled_cache: crate::session_settled::NOT_SETTLED,
            usage_totals: UsageTotals::default(),
            ownership,
            writer_token,
            resident_store,
            resident_blobs_dir,
            call_keys: crate::session_file_call_keys::SessionFileCallKeys::default(),
            durable: None,
            pending_projection_capture: Arc::new(Mutex::new(None)),
            bind_pending: false,
            bind_raced: false,
            projection_warning_listeners: Arc::new(Mutex::new(Vec::new())),
            mirror_trimmed: false,
            full_entry_count: 0,
            trimmed_entry_count: 0,
            write_fence: Arc::new(Mutex::new(
                crate::session_write_fence::SessionWriteFence::new(),
            )),
            history_generation: 0,
            verbatim_from_count: 0,
            history_reductions: crate::session_history_reduce::HistoryReductions::new(),
        };
        if persist && !manager.session_dir.is_empty() {
            create_session_dir(&manager.session_dir);
        }
        if persist {
            crate::session_write_reservation::register_session_writer(&manager.writer_owner());
        }
        manager
    }

    pub fn dispose(&mut self) {
        self.transcript_file.reset();
        crate::session_write_reservation::unregister_session_writer(&self.writer_owner());
        {
            let mut ownership = self
                .ownership
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ownership.hold = None;
            ownership.retention_lock = None;
        }
        self.release_blobs_dir_unless_shared();
        // Entries stay readable after disposal (callers audit them for late applies); only the
        // derived materialized view is dropped.
        self.invalidate_entries_cache();
    }

    #[cfg(test)]
    pub(crate) fn has_materialized_view(&self) -> bool {
        self.entries_cache
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    pub fn drop_materialized_cache(&self) {
        *self
            .entries_cache
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    pub fn park_idle_memory(&mut self) -> bool {
        let parked = self.park_idle_memory_unspilled();
        if parked {
            self.resident_store.spill_resident();
        }
        parked
    }

    /// `park_idle_memory` without its final spill: tokenizes the mirror into the resident store
    /// and leaves the blob writes to the caller, which can run them outside the manager lock.
    pub(crate) fn park_idle_memory_unspilled(&mut self) -> bool {
        if !self.persist
            || !self.flushed
            || self.resident_store.resolved_blobs_dir().is_none()
            || !self
                .session_file
                .as_ref()
                .is_some_and(|path| Path::new(path).exists())
        {
            return false;
        }
        let store = self.resident_store.clone();
        for entry in &mut self.file_entries {
            store.externalize_in_place_with_min(entry, 1024);
        }
        self.invalidate_entries_cache();
        self.file_entries.shrink_to_fit();
        true
    }

    fn writer_owner(&self) -> Arc<dyn crate::session_write_reservation::SessionWriterOwner> {
        self.writer_token.clone() as Arc<dyn crate::session_write_reservation::SessionWriterOwner>
    }

    fn sync_session_file_ownership(&self) {
        self.sync_session_file_hold(false);
    }

    fn sync_session_file_hold(&self, expect_existing: bool) {
        let hold = if self.persist {
            self.session_file
                .as_ref()
                .map(|file| {
                    crate::schedule::runner_lease::hold_session_file(
                        Path::new(file),
                        &self.session_id,
                        &self.cwd,
                        expect_existing,
                    )
                })
                .transpose()
        } else {
            Ok(None)
        };
        let mut ownership = self
            .ownership
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // The sidecar needs no existing session file, so a new session is covered from the start.
        // An unchanged session keeps its lock: taking a second one would conflict with it.
        let wanted = self
            .session_file
            .as_deref()
            .filter(|_| self.persist)
            .map(|file| retention_lock_path(Path::new(file)));
        if wanted.as_ref() != ownership.retention_lock.as_ref().map(|lock| &lock.path) {
            ownership.retention_lock = None;
            ownership.retention_lock_error = None;
            if let Some(file) = self.session_file.as_deref().filter(|_| self.persist) {
                match open_retention_lock(Path::new(file)) {
                    Ok(lock) => ownership.retention_lock = Some(Arc::new(lock)),
                    Err(error) => {
                        let message = format!(
                            "Session retention lock unavailable for {file}: {error}; other processes may prune this session"
                        );
                        crate::hidden_stdout_log::append_debug_note(&message);
                        ownership.retention_lock_error = Some(message);
                    }
                }
            }
        }
        ownership.session_file = self.session_file.clone();
        match hold {
            Ok(hold) => {
                ownership.hold = hold;
                ownership.hold_error = None;
            }
            Err(error) => {
                ownership.hold = None;
                ownership.hold_error = Some(error.to_string());
            }
        }
    }

    /// Why this session could not be protected from other processes' retention pruning, if so.
    pub fn retention_lock_error(&self) -> Option<String> {
        self.ownership
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retention_lock_error
            .clone()
    }

    fn check_session_hold(&self) -> Result<(), String> {
        match &self
            .ownership
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .hold_error
        {
            Some(error) => Err(error.clone()),
            None => Ok(()),
        }
    }

    fn sync_resident_blobs_dir(&self) {
        *self
            .resident_blobs_dir
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = self.blobs_dir();
    }

    /// Must follow every mutation of `file_entries`: drops the shared materialized view.
    fn invalidate_entries_cache(&mut self) {
        *self
            .entries_cache
            .0
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    fn externalize_file_entries(&mut self) {
        self.invalidate_entries_cache();
        let store = self.resident_store.clone();
        // PERF-DIVERGENCE(senpi session-manager.ts): upstream maps each entry to an externalized copy;
        // this rewrites large strings in place, so loading a session never holds two full histories,
        // and trims the spare capacity parsing leaves in every object and array. Same values.
        for entry in &mut self.file_entries {
            store.externalize_in_place(entry);
            shrink_json_to_fit(entry);
        }
    }

    fn blobs_dir(&self) -> Option<String> {
        if !self.persist || self.session_id.is_empty() {
            return None;
        }
        Some(
            Path::new(&self.session_dir)
                .join("resident-blobs")
                .join(&self.session_id)
                .to_string_lossy()
                .into_owned(),
        )
    }

    fn release_blobs_dir_unless_shared(&self) {
        let blobs_dir = self.blobs_dir().filter(|_| {
            !self.session_file.as_ref().is_some_and(|session_file| {
                crate::session_write_reservation::has_other_live_session_writer(
                    session_file,
                    &self.writer_owner(),
                )
            })
        });
        // A spill still running for this session (the idle release writes blobs outside the
        // manager lock) finishes first, and none started from an earlier ticket writes afterwards.
        self.resident_store.release_blobs(blobs_dir.as_deref());
    }

    pub fn create(
        cwd: &str,
        session_dir: Option<&str>,
        options: Option<NewSessionOptions>,
    ) -> Self {
        let dir = session_dir
            .map(str::to_owned)
            .unwrap_or_else(|| get_default_session_dir(cwd));
        let mut manager = Self::build(cwd, &dir, true);
        manager.new_session(options);
        manager
    }

    pub fn fork_from(
        source_path: &str,
        target_cwd: &str,
        session_dir: Option<&str>,
        options: Option<NewSessionOptions>,
    ) -> Result<Self, String> {
        let resolved_source_path = resolve_moved_session_path(&resolve_path(
            source_path,
            source_path,
            &PathInputOptions::default(),
        ));
        let resolved_target_cwd = resolve_moved_session_path(&resolve_path(
            target_cwd,
            target_cwd,
            &PathInputOptions::default(),
        ));
        let source_entries = match crate::session_entry_file::read_fork_source(
            &resolved_source_path,
        ) {
            crate::session_entry_file::ForkSource::Empty => {
                return Err(format!(
                    "Cannot fork: source session file is empty or has no readable entries: {resolved_source_path}"
                ));
            }
            crate::session_entry_file::ForkSource::NotASession => {
                return Err(format!(
                    "Cannot fork: source file is not a session file (no entry has a session header or a session entry shape): {resolved_source_path}"
                ));
            }
            crate::session_entry_file::ForkSource::Session(entries)
            | crate::session_entry_file::ForkSource::Headerless(entries) => entries,
        };
        let dir = session_dir
            .map(|session_dir| normalize_path(session_dir, &PathInputOptions::default()))
            .unwrap_or_else(|| get_default_session_dir(&resolved_target_cwd));
        try_create_session_dir(&dir).map_err(|message| format!("Cannot fork: {message}"))?;
        if let Some(id) = options.as_ref().and_then(|options| options.id.as_deref()) {
            assert_valid_session_id(id);
        }
        let new_session_id = options
            .as_ref()
            .and_then(|options| options.id.clone())
            .unwrap_or_else(create_session_id);
        let timestamp = now_iso_millis();
        let file_timestamp = timestamp.replace([':', '.'], "-");
        let new_session_file = Path::new(&dir)
            .join(format!("{file_timestamp}_{new_session_id}.jsonl"))
            .to_string_lossy()
            .into_owned();
        crate::session_write_reservation::reserve_session_write(&new_session_file);
        let fork_hold = crate::schedule::runner_lease::hold_session_file(
            Path::new(&new_session_file),
            &new_session_id,
            &resolved_target_cwd,
            false,
        )
        .map_err(|error| error.to_string())?;
        let last_copied_entry_id = source_entries
            .iter()
            .rev()
            .find(|entry| entry_type(entry) != "session")
            .and_then(|entry| entry.get("id").and_then(Value::as_str));
        let header = json!({
            "type": "session",
            "version": CURRENT_SESSION_VERSION,
            "id": new_session_id,
            "timestamp": timestamp,
            "cwd": resolved_target_cwd,
            "parentSession": resolved_source_path,
            "forkedFromLeafId": last_copied_entry_id,
        });
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&new_session_file)
            .map_err(|error| format!("Cannot fork: {error}"))?;
        file.write_all(serialize_entry(&header).as_bytes())
            .map_err(|error| error.to_string())?;
        file.write_all(b"\n").map_err(|error| error.to_string())?;
        for entry in &source_entries {
            if entry_type(entry) != "session" {
                file.write_all(serialize_entry(entry).as_bytes())
                    .map_err(|error| error.to_string())?;
                file.write_all(b"\n").map_err(|error| error.to_string())?;
            }
        }
        drop(file);
        let manager = Self::open(
            &new_session_file,
            Some(&dir),
            Some(&resolved_target_cwd),
            None,
        );
        drop(fork_hold);
        manager
    }

    /// senpi `SessionManager.open`: fails (rather than panicking) on a non-empty file that does not
    /// parse as a session, with senpi's `Session file is not a valid ... session` message.
    pub fn open(
        path: &str,
        session_dir: Option<&str>,
        cwd_override: Option<&str>,
        options: Option<NewSessionOptions>,
    ) -> Result<Self, String> {
        let process_cwd = std::env::current_dir()
            .map(|cwd| cwd.to_string_lossy().into_owned())
            .unwrap_or_default();
        let resolved_path = resolve_moved_session_path(&resolve_path(
            path,
            &process_cwd,
            &PathInputOptions::default(),
        ));
        crate::session_write_reservation::reserve_session_write(&resolved_path);
        // PERF-DIVERGENCE(senpi session-manager.ts): like upstream's readSessionHeader, open reads only the
        // header for its cwd and hold; set_session_file below is the one full load (the port used to parse
        // the whole file twice). A header past the bounded scan limit falls back to streaming line-by-line
        // until the first parsable record, without loading the rest of the file.
        let header = read_session_header_streaming(&resolved_path);
        let header_cwd = header
            .as_ref()
            .and_then(|header| header.get("cwd"))
            .and_then(Value::as_str)
            .map(resolve_moved_session_path);
        let cwd = cwd_override
            .map(str::to_owned)
            .or(header_cwd)
            .unwrap_or_else(|| process_cwd.clone());
        let opening_hold = if let Some(id) = header
            .as_ref()
            .and_then(|header| header.get("id"))
            .and_then(Value::as_str)
        {
            Some(
                crate::schedule::runner_lease::hold_session_file(
                    Path::new(&resolved_path),
                    id,
                    &cwd,
                    true,
                )
                .map_err(|error| error.to_string())?,
            )
        } else {
            None
        };
        // The final unterminated or torn line is settled by set_session_file, on every append-open path.
        // If no session_dir is provided, derive it from the file's parent directory.
        let dir = match session_dir {
            Some(session_dir) => normalize_path(session_dir, &PathInputOptions::default()),
            None => Path::new(&resolved_path)
                .parent()
                .map(|parent| parent.to_string_lossy().into_owned())
                .unwrap_or_default(),
        };
        let mut manager = Self::build(&cwd, &dir, true);
        manager.set_session_file(&resolved_path, options)?;
        drop(opening_hold);
        if header.is_some() {
            manager.resident_store.spill_resident();
        }
        // The load's transient parse buffers are free now; hand their pages back instead of keeping
        // them as fragmented heap for the life of the session.
        maho_tool_child::allocator::reclaim_unused_heap();
        Ok(manager)
    }

    /// senpi `continueRecent`: only a session of `cwd` is continued (senpi filters a custom session dir
    /// only; mhc also the default one, which another cwd can share). A resumed session keeps the launch cwd;
    /// set_session_file settles its final line like every append-open path (senpi#4295).
    pub fn continue_recent(cwd: &str, session_dir: Option<&str>) -> Result<Self, String> {
        match Self::recent_session_file(cwd, session_dir) {
            Some(path) => Self::continue_recent_file(cwd, session_dir, &path),
            None => {
                let dir = match session_dir {
                    Some(session_dir) => normalize_path(session_dir, &PathInputOptions::default()),
                    None => get_default_session_dir(cwd),
                };
                Ok(Self::create(cwd, Some(&dir), None))
            }
        }
    }

    /// Opens an already-resolved recent session file with `continue_recent`'s launch-cwd semantics,
    /// avoiding a duplicate directory scan when the caller already located `path`.
    pub fn continue_recent_file(
        cwd: &str,
        session_dir: Option<&str>,
        path: &str,
    ) -> Result<Self, String> {
        let dir = match session_dir {
            Some(session_dir) => normalize_path(session_dir, &PathInputOptions::default()),
            None => get_default_session_dir(cwd),
        };
        let mut manager = Self::build(cwd, &dir, true);
        manager.set_session_file(path, None)?;
        Ok(manager)
    }

    /// The file `continue_recent` would open, found without loading it.
    pub fn recent_session_file(cwd: &str, session_dir: Option<&str>) -> Option<String> {
        Self::recent_session_file_with(cwd, session_dir, &get_agent_dir())
    }

    fn recent_session_file_with(
        cwd: &str,
        session_dir: Option<&str>,
        agent_dir: &str,
    ) -> Option<String> {
        let dir = match session_dir {
            Some(session_dir) => normalize_path(session_dir, &PathInputOptions::default()),
            None => get_default_session_dir_with(cwd, agent_dir),
        };
        let filter = session_dir_cwd_filter_with(cwd, &dir, agent_dir);
        find_most_recent_session(&dir, Some(&filter))
    }

    pub fn in_memory(
        cwd: &str,
        options: Option<NewSessionOptions>,
        entries: Option<Vec<Value>>,
    ) -> Self {
        let mut manager = Self::build(cwd, "", false);
        manager.new_session(options);
        if let Some(entries) = entries
            && !entries.is_empty()
        {
            let header = entries
                .iter()
                .find(|entry| entry_type(entry) == "session")
                .cloned();
            if let Some(header) = header {
                manager.file_entries = entries;
                manager.call_keys.adopt(&mut manager.file_entries);
                manager.session_id = header
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                migrate_to_current_version(&mut manager.file_entries);
            } else {
                manager.new_session(None);
                let mut ingested = entries;
                manager.call_keys.adopt(&mut ingested);
                manager.file_entries.extend(ingested);
            }
            manager.externalize_file_entries();
            manager.build_index();
        }
        manager
    }

    pub fn reload_from_disk(&mut self) -> Result<(), String> {
        let Some(session_file) = self.session_file.clone() else {
            return Ok(());
        };
        if !Path::new(&session_file).exists() {
            return Ok(());
        }
        // Only whether the file holds a valid session matters here; set_session_file does the one full load.
        if read_session_header(&session_file).is_none()
            && load_entries_from_file(&session_file).is_empty()
        {
            return Ok(());
        }
        self.set_session_file(&session_file, None)
    }

    pub fn set_session_file(
        &mut self,
        session_file: &str,
        options: Option<NewSessionOptions>,
    ) -> Result<(), String> {
        self.owned_header_file = None;
        let session_file = resolve_moved_session_path(session_file);
        let session_file = session_file.as_str();
        if self.persist {
            let resolved = resolve_path(session_file, session_file, &PathInputOptions::default());
            crate::session_write_reservation::reserve_session_write(&resolved);
            self.write_fence
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .opened(&resolved)
                .map_err(|error| error.to_string())?;
        }
        let resolved_file = resolve_path(session_file, session_file, &PathInputOptions::default());
        if self.session_file.as_deref() != Some(resolved_file.as_str()) {
            self.durable = None;
        }
        let recovery_cause = if self.session_file.as_deref() == Some(resolved_file.as_str())
            && self.tail_may_be_torn
        {
            self.torn_tail_cause
        } else {
            crate::session_write_recovery::SessionRecoveryCause::Unknown
        };
        self.tail_may_be_torn = false;
        self.torn_tail_cause = crate::session_write_recovery::SessionRecoveryCause::Unknown;
        self.session_file = Some(resolved_file);
        self.transcript_file.reset();
        self.mirror_trimmed = false;
        self.trimmed_entry_count = 0;
        self.resident_store.clear();
        self.call_keys.clear();
        let Some(current) = self.session_file.clone() else {
            return Ok(());
        };
        let result = self.load_session_file(&current, options, recovery_cause);
        if result.is_ok() {
            self.journal_replace();
        }
        result
    }

    fn load_session_file(
        &mut self,
        current: &str,
        options: Option<NewSessionOptions>,
        recovery_cause: crate::session_write_recovery::SessionRecoveryCause,
    ) -> Result<(), String> {
        let current = current.to_owned();
        if Path::new(&current).exists() {
            // This process opens the session for append; a final line torn by an interrupted write is set aside
            // now (senpi#4295: every open path, `-c` included), never from read-only load_entries_from_file callers.
            if self.persist {
                self.settle_final_line(&current, recovery_cause)?;
            }
            // PERF-DIVERGENCE(senpi session-manager.ts): upstream parses every entry, then externalizes the
            // list. Here each entry's large strings move into a staging store as its line is parsed and are
            // handed to the resident store once this session's blob directory is settled, so loading never
            // holds the whole parsed history and leaves far less fragmented heap. Same entries and strings.
            //
            // The threshold matches the idle park's 1 KiB rather than the 32 KiB
            // `externalize_in_place` default: measured on a 131 MiB session, strings below 32 KiB were
            // 82.5 MiB of the 122.7 MiB of string payload (8-32 KiB: 48.2 MiB over 3,160 strings,
            // 1-8 KiB: 34.3 MiB over 10,106), so a 32 KiB floor left most of the payload resident for the
            // whole session. Every string externalized here is one the idle park would externalize, but
            // the park then spills all of them to disk while this only sends what exceeds the store's
            // budget there.
            const LOAD_EXTERNALIZE_MIN_BYTES: usize = 1024;
            let staging = crate::session_resident_store::ResidentStringStore::new(
                crate::session_resident_store::ResidentStringStoreOptions {
                    max_bytes: Some(usize::MAX),
                    blobs_dir: None,
                },
            );
            let mut prepare = |entry: &mut Value| {
                staging.externalize_in_place_with_min(entry, LOAD_EXTERNALIZE_MIN_BYTES);
                shrink_json_to_fit(entry);
            };
            let (entries, identity) = if self.captures_transcript_base {
                crate::session_entry_file::load_entries_from_file_with_identity_prepared(
                    &current,
                    &mut prepare,
                )
            } else {
                (
                    load_entries_from_file_prepared(&current, &mut prepare),
                    None,
                )
            };
            let mut entries = entries;
            self.call_keys.adopt(&mut entries);
            if self.captures_transcript_base && !entries.is_empty() {
                self.transcript_file.capture(identity, Some(&entries));
            }
            if entries.is_empty() {
                let size = std::fs::metadata(&current)
                    .map(|metadata| metadata.len())
                    .unwrap_or(0);
                if size > 0 {
                    return Err(format!(
                        "Session file is not a valid {} session: {current}",
                        app_name()
                    ));
                }
                // An empty file carries no identity yet, so a caller-supplied id (or the file name's) still applies.
                self.reset_to_new_session(with_file_name_id(&current, options));
                self.sync_session_file_ownership();
                self.check_session_hold()?;
                self.rewrite_file();
                self.flushed = true;
                return Ok(());
            }
            self.file_entries = entries;
            self.invalidate_entries_cache();
            self.session_id = self
                .file_entries
                .iter()
                .find(|entry| entry_type(entry) == "session")
                .and_then(|header| header.get("id"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(create_session_id);
            self.sync_session_file_hold(true);
            self.check_session_hold()?;
            self.sync_resident_blobs_dir();
            // Blobs left under this id by a process that is gone are a disposable cache: the JSONL
            // is the authority for every entry, so clearing them bounds the directory to one process lifetime.
            self.release_blobs_dir_unless_shared();
            self.resident_store.absorb(&staging);
            if migrate_to_current_version(&mut self.file_entries) {
                self.rewrite_file();
            }
            self.build_index();
            self.pack_superseded_entries();
            self.flushed = true;
        } else {
            // A caller-chosen id (or the id the file name carries) is already held in the caller's own
            // records: the file has to answer to it now, or a reopen before the first reply would mint another.
            let created = with_file_name_id(&current, options);
            let explicit_id = created.as_ref().and_then(|options| options.id.clone());
            self.reset_to_new_session(created);
            self.sync_session_file_ownership();
            self.check_session_hold()?;
            if explicit_id.is_some() {
                self.rewrite_file();
                self.flushed = true;
            }
        }
        Ok(())
    }

    /// Packs (`pack_entry`) the loaded entries before the kept window of the latest compaction on
    /// the current branch. No context reads them again while the leaf stays after that window, but
    /// the branch, tree, export and state-restoring readers do, so they are packed, not dropped.
    // PERF-DIVERGENCE(senpi session-manager.ts): upstream keeps every loaded entry as an object;
    // here the entries a compaction superseded are held as JSON text until they are read. Same
    // values.
    fn pack_superseded_entries(&mut self) {
        let context = context_entry_refs(self.resident_path_refs(self.leaf_id.as_deref()));
        let [compaction, first_kept, ..] = context[..] else {
            return;
        };
        if entry_type(compaction) != "compaction" {
            return;
        }
        let Some(kept_from) = first_kept
            .get("id")
            .and_then(Value::as_str)
            .and_then(|id| self.by_id.get(id).copied())
        else {
            return;
        };
        for entry in &mut self.file_entries[..kept_from] {
            crate::session_resident_store::pack_entry(entry);
        }
    }

    /// Undoes `pack_superseded_entries` before the leaf moves to where packed entries may be context.
    fn unpack_entries(&mut self) {
        self.file_entries
            .iter_mut()
            .for_each(crate::session_resident_store::unpack_entry);
    }

    pub fn new_session(&mut self, options: Option<NewSessionOptions>) -> Option<String> {
        self.durable = None;
        let timestamp = self.reset_to_new_session(options);
        self.owned_header_file = None;
        if self.persist {
            let file_timestamp = timestamp.replace([':', '.'], "-");
            let dir = self.move_to_home_session_dir();
            let path = Path::new(&dir)
                .join(format!("{file_timestamp}_{}.jsonl", self.session_id))
                .to_string_lossy()
                .into_owned();
            crate::session_write_reservation::reserve_session_write(&path);
            self.session_file = Some(path);
        }
        self.sync_session_file_ownership();
        self.journal_replace();
        self.session_file.clone()
    }

    fn reset_to_new_session(&mut self, options: Option<NewSessionOptions>) -> String {
        if let Some(id) = options.as_ref().and_then(|options| options.id.as_deref()) {
            assert_valid_session_id(id);
        }
        // Capture the previous backing before the id changes: clear() below resolves against the
        // new id, so it would otherwise leak the old session's blob directory on disk.
        let previous_blobs_dir = self.resident_store.resolved_blobs_dir();
        self.session_id = options
            .as_ref()
            .and_then(|options| options.id.clone())
            .unwrap_or_else(create_session_id);
        self.sync_resident_blobs_dir();
        let timestamp = now_iso_millis();
        let mut header = Map::new();
        header.insert("type".to_owned(), Value::from("session"));
        header.insert("version".to_owned(), Value::from(CURRENT_SESSION_VERSION));
        header.insert("id".to_owned(), Value::from(self.session_id.clone()));
        header.insert("timestamp".to_owned(), Value::from(timestamp.clone()));
        header.insert("cwd".to_owned(), Value::from(self.cwd.clone()));
        if let Some(parent_session) = options
            .as_ref()
            .and_then(|options| options.parent_session.clone())
        {
            header.insert("parentSession".to_owned(), Value::from(parent_session));
        }
        if let Some(forked_from_leaf_id) = options
            .as_ref()
            .and_then(|options| options.forked_from_leaf_id.clone())
        {
            header.insert(
                "forkedFromLeafId".to_owned(),
                Value::from(forked_from_leaf_id),
            );
        }
        if let Some(spawned_by) = options
            .as_ref()
            .and_then(|options| options.spawned_by.as_ref())
            && let Ok(val) = serde_json::to_value(spawned_by)
        {
            header.insert("spawnedBy".to_owned(), val);
        }
        self.file_entries = vec![Value::Object(header)];
        self.call_keys.clear();
        self.transcript_file.reset();
        self.history_generation += 1;
        self.verbatim_from_count = 0;
        self.invalidate_entries_cache();
        self.mirror_trimmed = false;
        self.trimmed_entry_count = 0;
        self.full_entry_count = 0;
        self.resident_store.clear();
        if let Some(previous_blobs_dir) = previous_blobs_dir {
            self.resident_store
                .release_blobs(Some(previous_blobs_dir.as_str()));
        }
        self.by_id.clear();
        self.labels_by_id.clear();
        self.label_timestamps_by_id.clear();
        self.leaf_id = None;
        self.session_name_cache = None;
        self.archived_cache = false;
        self.settled_cache = crate::session_settled::NOT_SETTLED;
        self.usage_totals = UsageTotals::default();
        self.flushed = false;
        timestamp
    }

    fn build_index(&mut self) {
        if !self.mirror_trimmed {
            self.verbatim_from_count = 0;
        }
        self.history_generation += 1;
        self.by_id.clear();
        self.labels_by_id.clear();
        self.label_timestamps_by_id.clear();
        self.leaf_id = None;
        self.session_name_cache = None;
        if !self.mirror_trimmed {
            self.archived_cache = false;
            self.settled_cache = crate::session_settled::NOT_SETTLED;
            self.usage_totals = UsageTotals::default();
        }
        // Nothing below reads the mirror, so it is lent to the loop instead of cloned.
        let entries = std::mem::take(&mut self.file_entries);
        let mut full_entry_count = 0;
        for (order, entry) in entries.iter().enumerate() {
            if entry_type(entry) == "session" {
                continue;
            }
            full_entry_count += 1;
            let Some(id) = entry.get("id").and_then(Value::as_str).map(str::to_owned) else {
                continue;
            };
            self.by_id.insert(id.clone(), order);
            self.leaf_id = Some(id.clone());
            if !self.mirror_trimmed {
                let entry = crate::session_resident_store::unpacked_entry(entry);
                self.accumulate_usage(&entry);
                self.note_session_flags(&entry);
            }
            if entry_type(entry) == "session_info" {
                // A name of 1 KiB or more is a resident-store token at this point; caching the token
                // would show it as the session title and, through the label path below, persist it.
                self.session_name_cache = entry
                    .get("name")
                    .and_then(Value::as_str)
                    .map(|name| self.resident_store.materialize_string(name, None))
                    .map(|name| name.trim().to_owned())
                    .filter(|name| !name.is_empty());
            }
            if entry_type(entry) == "label" {
                let target = entry
                    .get("targetId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                match entry
                    .get("label")
                    .and_then(Value::as_str)
                    .map(|label| self.resident_store.materialize_string(label, None))
                    .filter(|label| !label.is_empty())
                {
                    Some(label) => {
                        self.labels_by_id.insert(target.clone(), label.to_owned());
                        if let Some(timestamp) = entry.get("timestamp").and_then(Value::as_str) {
                            self.label_timestamps_by_id
                                .insert(target, timestamp.to_owned());
                        }
                    }
                    None => {
                        self.labels_by_id.remove(&target);
                        self.label_timestamps_by_id.remove(&target);
                    }
                }
            }
        }
        self.file_entries = entries;
        // A trimmed mirror cannot replace the full-history count.
        if !self.mirror_trimmed {
            self.full_entry_count = full_entry_count;
        }
    }

    fn accumulate_usage(&mut self, entry: &Value) {
        if entry_type(entry) != "message" {
            return;
        }
        let Some(message) = entry.get("message") else {
            return;
        };
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            return;
        }
        let Some(usage) = message.get("usage") else {
            return;
        };
        self.usage_totals.input += usage.get("input").and_then(Value::as_i64).unwrap_or(0);
        self.usage_totals.output += usage.get("output").and_then(Value::as_i64).unwrap_or(0);
        self.usage_totals.cache_read += usage.get("cacheRead").and_then(Value::as_i64).unwrap_or(0);
        self.usage_totals.cache_write +=
            usage.get("cacheWrite").and_then(Value::as_i64).unwrap_or(0);
        self.usage_totals.cost += usage
            .get("cost")
            .and_then(|cost| cost.get("total"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        if usage
            .get("costUnknown")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            self.usage_totals.cost_unknown = true;
        }
        let cache_read = usage.get("cacheRead").and_then(Value::as_i64).unwrap_or(0);
        let latest_prompt_tokens = usage.get("input").and_then(Value::as_i64).unwrap_or(0)
            + cache_read
            + usage.get("cacheWrite").and_then(Value::as_i64).unwrap_or(0);
        self.usage_totals.latest_cache_hit_rate = (latest_prompt_tokens > 0)
            .then(|| cache_read as f64 / latest_prompt_tokens as f64 * 100.0);
    }

    /// senpi `persistHeaderNow`: a session exposed to other processes needs its id on disk before the first
    /// assistant message would write it; later entries then append at once.
    pub fn persist_header_now(&mut self) -> Result<(), String> {
        if !self.persist || self.session_file.is_none() || self.flushed {
            return Ok(());
        }
        self.rewrite_file();
        if let Some(error) = self.last_write_error.take() {
            return Err(error);
        }
        self.flushed = true;
        self.owned_header_file = self.session_file.clone();
        Ok(())
    }

    /// senpi `discardHeaderOnlyFile`: removes the session file when this process created it with
    /// `persist_header_now` and it holds only setup entries (header, model, thinking level,
    /// configuration, labels), `custom` entries their writer marked `startupBookkeeping` and engine
    /// lifecycle bookkeeping (senpi#3864), then returns to buffering so a later entry cannot recreate a
    /// header-less file (senpi#3263). Any message, delivered `custom_message`, session name, other
    /// `custom` entry or usage record keeps the file, and a file opened from disk is never deleted here.
    pub fn discard_header_only_file(&mut self) -> bool {
        let Some(session_file) = self.session_file.clone() else {
            return false;
        };
        if !self.persist
            || !self.flushed
            || self.owned_header_file.as_deref() != Some(&session_file)
        {
            return false;
        }
        if !self.file_entries.iter().all(is_disposable_entry) {
            return false;
        }
        if let Err(error) = std::fs::remove_file(&session_file)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return false;
        }
        self.owned_header_file = None;
        self.flushed = false;
        self.transcript_file.reset();
        true
    }

    fn rewrite_file(&mut self) {
        if let Err(error) = self.check_session_hold() {
            eprintln!("cannot rewrite session: {error}");
            self.last_write_error = Some(error);
            return;
        }
        if !self.persist {
            return;
        }
        let Some(session_file) = self.session_file.clone() else {
            return;
        };
        let fence_result = self
            .write_fence
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .assert_owned(&session_file);
        if let Err(error) = fence_result {
            eprintln!("cannot rewrite session: {error}");
            self.last_write_error = Some(error.to_string());
            return;
        }
        crate::session_write_reservation::reserve_session_write(&session_file);
        if self.bind_pending {
            self.bind_raced = true;
        }
        let durable = self.durable.clone();
        if let Some(durable) = &durable {
            let header_line = self.header_line_for_store();
            let stored = self.stored_entries_for_store(&self.file_entries);
            if let Err(err) = durable.commit_rewrite(&header_line, stored) {
                self.last_write_error = Some(err);
                return;
            }
            if durable.projection_stale() {
                durable.schedule_repair(&session_file);
                return;
            }
        }
        let mut content = String::new();
        for entry in &self.file_entries {
            // PERF-DIVERGENCE(senpi session-manager.ts): upstream serializes each stored object directly; this borrows entries without resident tokens instead of deep-cloning them through materialize. Serialized text is identical.
            content.push_str(&serialize_entry(&self.materialize_for_write(entry)));
            content.push('\n');
        }
        let mut captured: Option<Option<crate::session_file_identity::FileIdentity>> = None;
        let mut record = |identity: Option<crate::session_file_identity::FileIdentity>| {
            captured = Some(identity)
        };
        let written = crate::session_file_replace::replace_file_atomically(
            Path::new(&session_file),
            &[content.as_bytes()],
            if self.captures_transcript_base {
                Some(&mut record as crate::session_file_replace::CaptureIdentity<'_>)
            } else {
                None
            },
        );
        if let Some(identity) = captured {
            self.capture_written_base(identity);
        }
        match written {
            Ok(()) => {
                if let Some(durable) = &durable {
                    durable.record_whole(&session_file);
                }
            }
            Err(error) => {
                if let Some(durable) = &durable {
                    durable.projection_failed(
                        &session_file,
                        &error.kind().to_string(),
                        &error.to_string(),
                    );
                    return;
                }
                self.last_write_error = Some(error.to_string());
                crate::hidden_stdout_log::append_debug_note(&format!(
                    "cannot rewrite session {session_file}: {error}"
                ));
            }
        }
    }

    /// The flushed session file is gone (an outside process removed it, or the directory around it) and an entry is
    /// due. Writes back everything memory still holds and tells the person once either way: the file comes back (with
    /// what it no longer holds named), or the failure is named instead of only logged.
    fn rewrite_vanished_file(&mut self, session_file: &str) -> std::io::Result<()> {
        match self.rewrite_history_from_memory(session_file) {
            Ok(recovery) => {
                self.unsaved_missing_file = None;
                // The file is new, so no earlier failed append left a fragment in it.
                self.tail_may_be_torn = false;
                self.report_recovery(recovery);
                Ok(())
            }
            Err(error) => {
                // Every append meets the same missing file until it can be written; the person hears of it once.
                if self.unsaved_missing_file.as_deref() != Some(session_file) {
                    self.unsaved_missing_file = Some(session_file.to_owned());
                    self.report_recovery(
                        crate::session_write_recovery::SessionRecovery::file_missing(
                            session_file,
                            Some(&error.to_string()),
                        ),
                    );
                }
                Err(error)
            }
        }
    }

    /// Writes a fresh, valid session file from the mirror. A trimmed mirror is already a session of its own (header,
    /// then the entries kept at the last compaction re-parented from a null root, the compaction and what followed),
    /// so it becomes the file's whole history and the history before that compaction is named as lost. Spilled strings
    /// whose blobs went with the session directory are replaced by `LOST_RESIDENT_TEXT`, never written as tokens.
    fn rewrite_history_from_memory(
        &mut self,
        session_file: &str,
    ) -> std::io::Result<crate::session_write_recovery::SessionRecovery> {
        if let Some(parent) = Path::new(session_file).parent() {
            std::fs::create_dir_all(parent)?;
        }
        let lost_contents = self.replace_lost_resident_strings();
        let earlier_history_lost = self.mirror_trimmed;
        if earlier_history_lost {
            // The rewritten file holds exactly the mirror, so whole-history readers must read the mirror from now on.
            // The usage already spent stays counted.
            let usage_totals = self.usage_totals.clone();
            self.mirror_trimmed = false;
            self.trimmed_entry_count = 0;
            self.build_index();
            self.usage_totals = usage_totals;
            self.invalidate_entries_cache();
        }
        self.rewrite_file();
        if let Some(error) = self.last_write_error.take() {
            return Err(std::io::Error::other(error));
        }
        if earlier_history_lost {
            self.journal_replace();
        }
        Ok(
            crate::session_write_recovery::SessionRecovery::file_rewritten(
                session_file,
                earlier_history_lost,
                lost_contents,
            ),
        )
    }

    /// Rematerializes every resident token the store still holds in memory and replaces the rest (their blobs are
    /// gone) with `LOST_RESIDENT_TEXT` in the mirror itself, so memory and the rewritten file agree. Returns how many
    /// strings were lost.
    fn replace_lost_resident_strings(&mut self) -> usize {
        let lost = std::cell::Cell::new(0usize);
        for index in 0..self.file_entries.len() {
            if !crate::session_resident_store::contains_resident_token(&self.file_entries[index]) {
                continue;
            }
            let before = lost.get();
            let recovered = self.resident_store.materialize_with(
                &self.file_entries[index],
                Some(&|_| {
                    lost.set(lost.get() + 1);
                    Some(LOST_RESIDENT_TEXT.to_owned())
                }),
            );
            if lost.get() > before {
                self.file_entries[index] = self.resident_store.externalize_owned(recovered);
            }
        }
        if lost.get() > 0 {
            self.invalidate_entries_cache();
        }
        lost.get()
    }

    fn persist_entry(&mut self, order: usize) -> std::io::Result<()> {
        self.check_session_hold().map_err(std::io::Error::other)?;
        if !self.persist {
            return Ok(());
        }
        let Some(session_file) = self.session_file.clone() else {
            return Ok(());
        };
        self.write_fence
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .assert_owned(&session_file)
            .map_err(std::io::Error::other)?;
        crate::session_write_reservation::reserve_session_write(&session_file);
        if self.bind_pending {
            self.bind_raced = true;
        }
        let durable = self.durable.clone();
        // PERF-DIVERGENCE(senpi session-manager.ts _persist): upstream scans every entry for an assistant message on each append; once flushed both branches below append the line regardless, so this skips the O(n) scan (and the materialize) then. Bytes written are identical.
        if self.flushed {
            // SAFETY-DIVERGENCE(packages/coding-agent/src/core/session-manager.ts): upstream's appendFileSync recreates a session file that is gone holding only the newest entry (no header, parent ids into lost entries) or throws when its directory is gone, and nothing tells the person; mhc never appends to a vanished file: it writes back everything memory holds (a trimmed mirror from its compaction, spilled strings whose blobs vanished as a placeholder) and warns once, naming what was lost.
            if std::fs::metadata(&session_file)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
            {
                return self.rewrite_vanished_file(&session_file);
            }
            // Present again: a later disappearance is a new one.
            self.unsaved_missing_file = None;
            let bound = if let Some(durable) = &durable {
                let entry_val = &self.file_entries[order];
                let entry_id = entry_val
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let line = serialize_entry(&self.materialize_for_write(entry_val));
                let stored = maho_agent::durable::StoredEntry {
                    key: crate::session_store::durable_binding::store_key_of(entry_id),
                    line,
                };
                durable
                    .commit_append(std::slice::from_ref(&stored))
                    .map_err(std::io::Error::other)?;
                if durable.projection_stale() {
                    durable.schedule_repair(&session_file);
                    return Ok(());
                }
                Some(stored)
            } else {
                None
            };
            if self.tail_may_be_torn {
                match crate::session_write_recovery::truncate_to_last_complete_line(
                    Path::new(&session_file),
                    self.torn_tail_cause,
                ) {
                    Ok(recovery) => {
                        self.tail_may_be_torn = false;
                        if let Some(recovery) = recovery {
                            self.report_recovery(recovery);
                        }
                    }
                    Err(error) => {
                        if let Some(durable) = &durable
                            && bound.is_some()
                        {
                            durable.projection_failed(
                                &session_file,
                                &error.kind().to_string(),
                                &error.to_string(),
                            );
                            return Ok(());
                        }
                        return Err(error);
                    }
                }
            }
            let persisted_entry = self.materialize_for_write(&self.file_entries[order]);
            let appended = append_line(&session_file, &persisted_entry);
            match appended {
                Ok(()) => {
                    if let (Some(durable), Some(stored)) = (&durable, bound) {
                        durable.projected(&session_file, stored);
                    }
                    return Ok(());
                }
                // Removed since the check above: `append_line` never creates the file.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return self.rewrite_vanished_file(&session_file);
                }
                Err(error) => {
                    self.tail_may_be_torn = true;
                    self.torn_tail_cause =
                        crate::session_write_recovery::session_recovery_cause(&error);
                    if let Some(durable) = &durable
                        && bound.is_some()
                    {
                        durable.projection_failed(
                            &session_file,
                            &error.kind().to_string(),
                            &error.to_string(),
                        );
                        return Ok(());
                    }
                    return Err(error);
                }
            }
        }
        let durable_lifecycle = {
            let entry = &self.file_entries[order];
            entry_type(entry) == "custom"
                && entry
                    .get("customType")
                    .and_then(Value::as_str)
                    .map(|ct| {
                        matches!(ct, "session-lifecycle" | "work-custody" | "child-lifecycle")
                    })
                    .unwrap_or(false)
        };
        let has_assistant = durable_lifecycle
            || self.file_entries.iter().any(|candidate| {
                entry_type(candidate) == "message"
                    && candidate
                        .get("message")
                        .and_then(|message| message.get("role"))
                        .and_then(Value::as_str)
                        == Some("assistant")
            });
        if has_assistant {
            self.rewrite_file();
            if let Some(error) = self.last_write_error.take() {
                return Err(std::io::Error::other(error));
            }
            self.flushed = true;
            // Lifecycle bookkeeping created this file before any conversation, so an empty session
            // can still discard it (senpi#3864).
            if !self.file_entries.iter().any(is_conversation_entry) {
                self.owned_header_file = Some(session_file);
            }
        }
        Ok(())
    }

    fn append_entry(&mut self, entry: Value) {
        self.append_entry_owned_by(entry, None);
    }

    fn append_entry_owned_by(
        &mut self,
        entry: Value,
        recovery_owner: Option<&crate::session_recovery_identity::RecoveryCarrier>,
    ) {
        self.apply_projection_capture();
        // PERF-DIVERGENCE(senpi session-manager.ts): upstream keeps one object per entry; the port deep-cloned each appended entry for externalize, for the push, and again for persist, so this moves the entry through externalize into file_entries and persists from there. Stored and written values are identical.
        let entry = self.resident_store.externalize_owned(entry);
        let id = entry.get("id").and_then(Value::as_str).map(str::to_owned);
        self.invalidate_entries_cache();
        if let Some(id) = id {
            self.by_id.insert(id.clone(), self.file_entries.len());
            self.leaf_id = Some(id);
        }
        self.full_entry_count += 1;
        self.accumulate_usage(&entry);
        self.note_session_flags(&entry);
        if entry_type(&entry) == "session_info" {
            self.session_name_cache = entry
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned);
        }
        if entry_type(&entry) == "label" {
            let target = entry
                .get("targetId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            match entry
                .get("label")
                .and_then(Value::as_str)
                .filter(|label| !label.is_empty())
            {
                Some(label) => {
                    self.labels_by_id.insert(target.clone(), label.to_owned());
                    if let Some(timestamp) = entry.get("timestamp").and_then(Value::as_str) {
                        self.label_timestamps_by_id
                            .insert(target, timestamp.to_owned());
                    }
                }
                None => {
                    self.labels_by_id.remove(&target);
                    self.label_timestamps_by_id.remove(&target);
                }
            }
        }
        // senpi's appendFileSync throws to the appending caller; the append_* surface here returns
        // the entry rather than a Result, so a failed write is reported instead of dropped.
        self.file_entries.push(entry);
        self.last_write_error = None;
        let unsaved_before = self.unsaved_missing_file.clone();
        if let Err(error) = self.persist_entry(self.file_entries.len() - 1) {
            self.last_write_error = Some(error.to_string());
            // A vanished file that still cannot be written back fails every append alike; it was logged once.
            if unsaved_before.is_some() && unsaved_before == self.unsaved_missing_file {
                return;
            }
            crate::output_guard::maho_write_stderr(&format!(
                "Failed to persist session entry to {}: {error}\n",
                self.session_file.as_deref().unwrap_or_default()
            ));
            return;
        }
        if self.transcript_journal.is_some() {
            let committed = &self.file_entries[self.file_entries.len() - 1];
            let id = committed
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let serialized = serialize_entry(&self.materialize_for_write(committed));
            let persistence = self.transcript_persistence();
            if let Some(journal) = &mut self.transcript_journal {
                journal.record([
                    crate::session_transcript_journal::TranscriptTransition::Append {
                        id,
                        entry: Some(serialized),
                        persistence,
                        owning_message_id: recovery_owner.map(|owner| owner.message_id.clone()),
                        recovery_epoch: recovery_owner.map(|owner| owner.epoch.clone()),
                    },
                ]);
            }
        }
    }

    /// Receives each repair of this session's file once (senpi#4295): a torn tail set aside on open, or the
    /// fragment of a failed append set aside before the next one. Repairs made before a listener exists are
    /// delivered on registration.
    pub fn on_recovery(&mut self, listener: RecoveryListener) {
        for recovery in std::mem::take(&mut self.pending_recoveries) {
            (listener.0)(&recovery);
        }
        self.recovery_listener = Some(listener);
    }

    /// Unregisters the recovery listener (senpi `onRecovery`'s returned disposer).
    pub fn clear_recovery_listener(&mut self) {
        self.recovery_listener = None;
    }

    fn report_recovery(&mut self, recovery: crate::session_write_recovery::SessionRecovery) {
        match &self.recovery_listener {
            Some(listener) => (listener.0)(&recovery),
            None => self.pending_recoveries.push(recovery),
        }
    }

    fn settle_final_line(
        &mut self,
        session_file: &str,
        cause: crate::session_write_recovery::SessionRecoveryCause,
    ) -> Result<(), String> {
        match crate::session_entry_file::terminate_final_session_line(
            Path::new(session_file),
            cause,
        )
        .map_err(|error| error.to_string())?
        {
            Some(crate::session_entry_file::FinalLineRepair::SetAside(recovery)) => {
                self.report_recovery(recovery)
            }
            Some(crate::session_entry_file::FinalLineRepair::Deferred) => {
                self.tail_may_be_torn = true;
                self.torn_tail_cause = cause;
            }
            None => {}
        }
        Ok(())
    }

    /// The identity of the descriptor that wrote the whole file is the base the written entries form.
    fn capture_written_base(
        &mut self,
        identity: Option<crate::session_file_identity::FileIdentity>,
    ) {
        let entries = self.file_entries.clone();
        self.transcript_file.capture(identity, Some(&entries));
        let persistence = self.transcript_persistence_with(true);
        let unavailable = self.transcript_file.unavailable;
        if let Some(journal) = &mut self.transcript_journal {
            if let Some(persistence) = persistence {
                journal.record([
                    crate::session_transcript_journal::TranscriptTransition::Persisted {
                        persistence,
                    },
                ]);
            } else if let Some(reason) = unavailable {
                journal.record([
                    crate::session_transcript_journal::TranscriptTransition::Unavailable { reason },
                ]);
            }
        }
    }

    fn apply_projection_capture(&mut self) {
        let capture = self
            .pending_projection_capture
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let Some(capture) = capture else { return };
        if self.session_file.as_deref() != Some(capture.path.as_str()) {
            return;
        }
        if let Some(identity) = &capture.identity {
            let current = std::fs::File::open(&capture.path).ok().and_then(|file| {
                crate::session_file_identity::capture_file_identity(&file, &capture.path)
            });
            if current.as_ref() != Some(identity) {
                self.mark_projection_capture_unavailable();
                return;
            }
        }
        let entries = match capture.contents {
            Some(contents) => match contents
                .lines()
                .map(serde_json::from_str)
                .collect::<Result<Vec<Value>, _>>()
            {
                Ok(entries) => entries,
                Err(error) => {
                    eprintln!("cannot capture projected transcript: {error}");
                    self.mark_projection_capture_unavailable();
                    return;
                }
            },
            None => self.file_entries.clone(),
        };
        let count = entries.len();
        self.transcript_file
            .capture(capture.identity, Some(&entries));
        let transition = if let Some(file_identity) = self.transcript_file.identity.clone() {
            crate::session_transcript_journal::TranscriptTransition::Persisted {
                persistence: crate::session_transcript_journal::TranscriptPersistence {
                    file_identity,
                    count,
                },
            }
        } else {
            crate::session_transcript_journal::TranscriptTransition::Unavailable {
                reason: crate::session_transcript_journal::TranscriptUnavailableReason::TranscriptFileIdentityUnavailable,
            }
        };
        if let Some(journal) = &mut self.transcript_journal {
            journal.record([transition]);
        }
    }

    fn mark_projection_capture_unavailable(&mut self) {
        self.transcript_file.capture(None, None);
        if let Some(journal) = &mut self.transcript_journal {
            journal.record([
                crate::session_transcript_journal::TranscriptTransition::Unavailable {
                    reason: crate::session_transcript_journal::TranscriptUnavailableReason::TranscriptFileIdentityUnavailable,
                },
            ]);
        }
    }

    /// Starts journaling committed transcript changes and returns the whole transcript they follow (R3.C1.1).
    pub fn begin_transcript_journal(
        &mut self,
    ) -> Vec<crate::session_transcript_journal::TranscriptTransition> {
        self.apply_projection_capture();
        self.transcript_journal =
            Some(crate::session_transcript_journal::TranscriptJournal::default());
        self.transcript_snapshot()
    }

    /// The transcript changes committed since the journal began or was last drained.
    pub fn drain_transcript(
        &mut self,
    ) -> Vec<crate::session_transcript_journal::TranscriptTransition> {
        self.apply_projection_capture();
        self.transcript_journal
            .as_mut()
            .map(crate::session_transcript_journal::TranscriptJournal::drain)
            .unwrap_or_default()
    }

    fn journal_replace(&mut self) {
        self.apply_projection_capture();
        if self.transcript_journal.is_none() {
            return;
        }
        let snapshot = self.transcript_snapshot();
        if let Some(journal) = &mut self.transcript_journal {
            journal.record(snapshot);
        }
    }

    fn journal_leaf(&mut self) {
        let leaf_id = self.leaf_id.clone();
        if let Some(journal) = &mut self.transcript_journal {
            journal.record([
                crate::session_transcript_journal::TranscriptTransition::Leaf { leaf_id },
            ]);
        }
    }

    fn transcript_snapshot(&self) -> Vec<crate::session_transcript_journal::TranscriptTransition> {
        if let Some(reason) = self.transcript_file.unavailable {
            return vec![
                crate::session_transcript_journal::TranscriptTransition::Unavailable { reason },
            ];
        }
        let base = self.transcript_file.base.clone();
        let len = self.file_entries.len() as i64;
        let unpersisted = if base.is_some() {
            self.full_entry_count as i64 - self.transcript_file.history as i64
        } else {
            len
        };
        let resident = if base.is_some() {
            len - 1
        } else if self.mirror_trimmed {
            -1
        } else {
            len
        };
        let tail = (unpersisted >= 0 && unpersisted <= resident)
            .then(|| &self.file_entries[(len - unpersisted) as usize..]);
        crate::session_transcript_journal::snapshot_transcript(
            base,
            tail,
            self.leaf_id.as_deref(),
            &mut |entry| serialize_entry(&self.materialize_for_write(entry)),
            self.transcript_persistence().as_ref(),
        )
    }

    fn transcript_persistence(
        &self,
    ) -> Option<crate::session_transcript_journal::TranscriptPersistence> {
        self.transcript_persistence_with(self.flushed)
    }

    fn transcript_persistence_with(
        &self,
        flushed: bool,
    ) -> Option<crate::session_transcript_journal::TranscriptPersistence> {
        if !flushed {
            return None;
        }
        Some(crate::session_transcript_journal::TranscriptPersistence {
            file_identity: self.transcript_file.identity.clone()?,
            count: self.full_entry_count + 1,
        })
    }

    pub fn last_persistence_error(&self) -> Option<&str> {
        self.last_write_error.as_deref()
    }

    pub fn take_write_error(&mut self) -> Option<String> {
        self.last_write_error.take()
    }

    pub fn append_entry_raw(&mut self, entry: Value) {
        self.append_entry(entry);
    }

    fn next_entry_id(&self) -> String {
        generate_id(|id| self.by_id.contains_key(id))
    }

    fn base_entry(&self, entry_type_name: &str) -> Map<String, Value> {
        let mut entry = Map::new();
        entry.insert("type".to_owned(), Value::from(entry_type_name));
        entry.insert("id".to_owned(), Value::from(self.next_entry_id()));
        match &self.leaf_id {
            Some(leaf) => entry.insert("parentId".to_owned(), Value::from(leaf.clone())),
            None => entry.insert("parentId".to_owned(), Value::Null),
        };
        entry.insert("timestamp".to_owned(), Value::from(now_iso_millis()));
        entry
    }

    pub fn append_message(&mut self, message: Value) -> Value {
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let mut entry = self.base_entry("message");
        entry.insert("message".to_owned(), message);
        let entry = Value::Object(entry);
        match role.as_deref() {
            Some("assistant") => self.call_keys.record_assistant(&entry, None, None),
            Some("toolResult") => {
                let leaf = self.leaf_id.clone();
                let by_id = &self.by_id;
                let file_entries = &self.file_entries;
                self.call_keys
                    .record_result(&entry, leaf.as_deref(), &|id| {
                        by_id.get(id).and_then(|&idx| file_entries.get(idx))
                    });
            }
            _ => {}
        }
        self.append_entry(entry.clone());
        entry
    }

    /// senpi `appendOwnedMessage`: `input_source` is where a user message came from (the `source` its
    /// `input` event reported). It is stored on the entry only, never on the provider message.
    pub fn append_owned_message(
        &mut self,
        message: Value,
        input_source: Option<maho_ext_api::InputSource>,
    ) -> Value {
        self.append_owned_message_with_recovery(message, input_source, None)
    }

    /// `appendOwnedMessage` with its `recoveryOwner`: the journal records the owning message id and
    /// recovery epoch; the record's bytes do not change.
    pub fn append_owned_message_with_recovery(
        &mut self,
        message: Value,
        input_source: Option<maho_ext_api::InputSource>,
        recovery_owner: Option<&crate::session_recovery_identity::RecoveryCarrier>,
    ) -> Value {
        self.append_owned_message_with_recovery_and_bridged(
            message,
            input_source,
            recovery_owner,
            None,
        )
    }

    pub fn append_owned_message_with_recovery_and_bridged(
        &mut self,
        message: Value,
        input_source: Option<maho_ext_api::InputSource>,
        recovery_owner: Option<&crate::session_recovery_identity::RecoveryCarrier>,
        bridged_calls: Option<&HashMap<usize, String>>,
    ) -> Value {
        let entry = self.owned_message_entry(message, input_source, recovery_owner, bridged_calls);
        self.append_entry_owned_by(entry.clone(), recovery_owner);
        entry
    }

    /// MessageEnd needs this entry's identity even when its disk write was refused.
    pub(crate) fn append_owned_message_id(
        &mut self,
        message: Value,
        input_source: Option<maho_ext_api::InputSource>,
        recovery_owner: Option<&crate::session_recovery_identity::RecoveryCarrier>,
    ) -> Option<String> {
        let entry = self.owned_message_entry(message, input_source, recovery_owner, None);
        let id = entry.get("id").and_then(Value::as_str).map(str::to_owned);
        self.append_entry_owned_by(entry, recovery_owner);
        id
    }

    fn owned_message_entry(
        &mut self,
        message: Value,
        input_source: Option<maho_ext_api::InputSource>,
        recovery_owner: Option<&crate::session_recovery_identity::RecoveryCarrier>,
        bridged_calls: Option<&HashMap<usize, String>>,
    ) -> Value {
        let mut entry = self.base_entry("message");
        entry.insert("message".to_owned(), message);
        if let Some(source) = input_source {
            let name = match source {
                maho_ext_api::InputSource::Interactive => "interactive",
                maho_ext_api::InputSource::Rpc => "rpc",
                maho_ext_api::InputSource::Extension => "extension",
            };
            entry.insert("inputSource".to_owned(), Value::from(name));
        }
        let entry = Value::Object(entry);
        match entry["message"].get("role").and_then(Value::as_str) {
            Some("assistant") => self.call_keys.record_assistant(
                &entry,
                recovery_owner.map(|o| o.message_id.as_str()),
                bridged_calls,
            ),
            Some("toolResult") => {
                let by_id = &self.by_id;
                let file_entries = &self.file_entries;
                self.call_keys
                    .record_result(&entry, self.leaf_id.as_deref(), &|id| {
                        by_id.get(id).and_then(|&idx| file_entries.get(idx))
                    });
            }
            _ => {}
        }
        entry
    }

    /// `entry` as the session file holds it: its persisted call keys back in place.
    pub fn persisted_entry(&self, entry: &Value) -> Value {
        self.call_keys.decorate(entry.clone())
    }

    pub fn append_thinking_level_change(
        &mut self,
        thinking_level: &str,
        thinking_selection: Option<Value>,
    ) -> Value {
        self.append_thinking_level_change_with_model(thinking_level, thinking_selection, None)
    }

    pub fn append_thinking_level_change_with_model(
        &mut self,
        thinking_level: &str,
        thinking_selection: Option<Value>,
        model: Option<(&str, &str)>,
    ) -> Value {
        self.append_thinking_level_change_context(thinking_level, thinking_selection, None, model)
    }

    pub fn append_thinking_level_change_with_context(
        &mut self,
        thinking_level: &str,
        thinking_selection: Option<Value>,
        source: Option<&str>,
        model: Option<&maho_ai::types::Model>,
    ) -> Value {
        self.append_thinking_level_change_context(
            thinking_level,
            thinking_selection,
            source,
            model.map(|model| (model.provider.as_str(), model.id.as_str())),
        )
    }

    fn append_thinking_level_change_context(
        &mut self,
        thinking_level: &str,
        thinking_selection: Option<Value>,
        source: Option<&str>,
        model: Option<(&str, &str)>,
    ) -> Value {
        let mut entry = self.base_entry("thinking_level_change");
        if let Some(source) = source {
            entry.insert("source".into(), Value::from(source));
        }
        entry.insert("thinkingLevel".to_owned(), Value::from(thinking_level));
        if let Some(selection) = thinking_selection {
            entry.insert("thinkingSelection".to_owned(), selection);
        }
        if let Some((provider, model_id)) = model {
            entry.insert("provider".to_owned(), Value::from(provider));
            entry.insert("modelId".to_owned(), Value::from(model_id));
        }
        let entry = Value::Object(entry);
        self.append_entry(entry.clone());
        entry
    }

    /// senpi `appendConfigurationUpdate`: a durable Responses configuration update.
    pub fn append_configuration_update(&mut self, effort: &str) -> Value {
        let mut entry = self.base_entry("configuration_update");
        entry.insert("reasoning".to_owned(), json!({ "effort": effort }));
        let entry = Value::Object(entry);
        self.append_entry(entry.clone());
        entry
    }

    /// senpi `appendModelChangeRejected` (#1526): record a refused model switch, which otherwise
    /// leaves no trace because no `model_change` is written. Budget numbers are present only for
    /// the context-budget reason.
    pub fn append_model_change_rejected(
        &mut self,
        provider: &str,
        model_id: &str,
        reason: &str,
        detail: &str,
        budget: Option<Map<String, Value>>,
    ) -> Value {
        let mut entry = self.base_entry("model_change_rejected");
        entry.insert("provider".to_owned(), Value::from(provider));
        entry.insert("modelId".to_owned(), Value::from(model_id));
        entry.insert("reason".to_owned(), Value::from(reason));
        entry.insert("detail".to_owned(), Value::from(detail));
        entry.extend(budget.unwrap_or_default());
        let entry = Value::Object(entry);
        self.append_entry(entry.clone());
        entry
    }

    pub fn append_model_change(
        &mut self,
        provider: &str,
        model_id: &str,
        reason: Option<&str>,
        original: Option<(&str, &str)>,
    ) -> Value {
        let mut entry = self.base_entry("model_change");
        entry.insert("provider".to_owned(), Value::from(provider));
        entry.insert("modelId".to_owned(), Value::from(model_id));
        if let Some(reason) = reason {
            entry.insert("reason".to_owned(), Value::from(reason));
        }
        if let Some((original_provider, original_model_id)) = original {
            entry.insert(
                "originalProvider".to_owned(),
                Value::from(original_provider),
            );
            entry.insert("originalModelId".to_owned(), Value::from(original_model_id));
        }
        let entry = Value::Object(entry);
        self.append_entry(entry.clone());
        entry
    }

    pub fn append_compaction(
        &mut self,
        summary: &str,
        first_kept_entry_id: &str,
        tokens_before: i64,
        details: Option<Value>,
        usage: Option<Value>,
        from_hook: Option<bool>,
    ) -> Value {
        self.append_compaction_with_reply_language(
            summary,
            first_kept_entry_id,
            tokens_before,
            details,
            usage,
            from_hook,
            crate::compaction_reply_language::CompactionReplyLanguageFields::default(),
        )
    }

    /// senpi `appendCompaction(..., replyLanguage)`: `reply_language` is the reply language the
    /// caller read from the context the compaction replaces (`compaction_reply_language_fields`,
    /// omo#11527); the append itself reads no history for it (senpi#8472). The entry also pins the
    /// session's first user message when the kept window starts after it (oh-my-openagent#9570).
    #[allow(clippy::too_many_arguments)]
    pub fn append_compaction_with_reply_language(
        &mut self,
        summary: &str,
        first_kept_entry_id: &str,
        tokens_before: i64,
        details: Option<Value>,
        usage: Option<Value>,
        from_hook: Option<bool>,
        reply_language: crate::compaction_reply_language::CompactionReplyLanguageFields,
    ) -> Value {
        let first_user_message = self.brief_before_kept_window(first_kept_entry_id);
        let mut entry = self.base_entry("compaction");
        entry.insert("summary".to_owned(), Value::from(summary));
        entry.insert(
            "firstKeptEntryId".to_owned(),
            Value::from(first_kept_entry_id),
        );
        entry.insert("tokensBefore".to_owned(), Value::from(tokens_before));
        if let Some(details) = details {
            entry.insert("details".to_owned(), details);
        }
        if let Some(usage) = usage {
            entry.insert("usage".to_owned(), usage);
        }
        if let Some(from_hook) = from_hook {
            entry.insert("fromHook".to_owned(), Value::from(from_hook));
        }
        reply_language.insert_into(&mut entry);
        if let Some(first_user_message) = first_user_message {
            entry.insert("firstUserMessage".to_owned(), first_user_message.to_value());
        }
        let entry = Value::Object(entry);
        self.append_entry(entry.clone());
        self.trim_mirror_after_compaction(&entry);
        entry
    }

    /// senpi `_briefBeforeKeptWindow`: the brief a compaction keeping `first_kept_entry_id` onward
    /// must pin (oh-my-openagent#9570): the one an earlier compaction pinned, or the first user
    /// message when the new kept window starts after it. The projection decides eligibility; the
    /// pin is materialized from the resident store, so it is stored with its full text.
    fn brief_before_kept_window(
        &self,
        first_kept_entry_id: &str,
    ) -> Option<crate::session_brief::SessionBrief> {
        let path = self.resident_path_refs(Some(self.leaf_id.as_deref().unwrap_or_default()));
        let located = crate::session_brief::brief_before_kept_window(&path, first_kept_entry_id)?;
        let holder = self
            .materialize_refs(std::iter::once(located.holder))
            .pop()?;
        if located.holder_is_message() {
            Some(crate::session_brief::SessionBrief {
                entry_id: located.brief.entry_id,
                message: holder.get("message")?.clone(),
            })
        } else {
            crate::session_brief::SessionBrief::of_compaction(&holder)
        }
    }

    fn trim_mirror_after_compaction(&mut self, compaction: &Value) {
        // An unflushed mirror is the only copy of its entries, so it is never trimmed.
        if !self.persist || !self.flushed {
            return;
        }
        let first_kept_entry_id = compaction.get("firstKeptEntryId").and_then(Value::as_str);
        let compaction_id = compaction.get("id").and_then(Value::as_str);
        let position = |id: Option<&str>| {
            self.file_entries
                .iter()
                .position(|entry| id.is_some() && entry.get("id").and_then(Value::as_str) == id)
        };
        let (Some(first_kept_index), Some(compaction_index)) =
            (position(first_kept_entry_id), position(compaction_id))
        else {
            return;
        };
        if compaction_index < first_kept_index {
            return;
        }
        let verbatim_start = self.file_entries.len().saturating_sub(
            self.full_entry_count
                .saturating_sub(self.verbatim_from_count),
        );
        if first_kept_index >= verbatim_start {
            self.verbatim_from_count = self
                .full_entry_count
                .saturating_sub(compaction_index + 1 - first_kept_index);
        }
        let header = self
            .file_entries
            .iter()
            .find(|entry| entry_type(entry) == "session")
            .cloned();
        let mut retained: Vec<Value> = self.file_entries[..first_kept_index]
            .iter()
            .filter(|entry| !matches!(entry_type(entry), "message" | "session"))
            .cloned()
            .chain(
                self.file_entries[first_kept_index..=compaction_index]
                    .iter()
                    .cloned(),
            )
            .collect();
        let mut parent_id = Value::Null;
        for entry in &mut retained {
            entry["parentId"] = parent_id;
            parent_id = entry.get("id").cloned().unwrap_or(Value::Null);
        }
        self.resident_store.spill_resident();
        self.mirror_trimmed = true;
        self.trimmed_entry_count = self.full_entry_count;
        self.file_entries = header.into_iter().chain(retained).collect();
        self.invalidate_entries_cache();
        self.externalize_file_entries();
        // A trim keeps the history; only a replacement of it changes the reduction memo's generation.
        let generation = self.history_generation;
        self.build_index();
        self.history_generation = generation;
    }

    pub fn append_branch_summary(
        &mut self,
        from_id: &str,
        summary: &str,
        details: Option<Value>,
        usage: Option<Value>,
        from_hook: Option<bool>,
    ) -> Value {
        let mut entry = self.base_entry("branch_summary");
        entry.insert("fromId".to_owned(), Value::from(from_id));
        entry.insert("summary".to_owned(), Value::from(summary));
        if let Some(details) = details {
            entry.insert("details".to_owned(), details);
        }
        if let Some(usage) = usage {
            entry.insert("usage".to_owned(), usage);
        }
        if let Some(from_hook) = from_hook {
            entry.insert("fromHook".to_owned(), Value::from(from_hook));
        }
        let entry = Value::Object(entry);
        self.append_entry(entry.clone());
        entry
    }

    pub fn append_custom(&mut self, custom_type: &str, data: Option<Value>) -> Value {
        self.append_custom_marked(custom_type, data, false)
    }

    /// senpi `appendCustomEntry(customType, data, { startupBookkeeping })`: a marked entry does not keep a
    /// conversation-free session's file (senpi#3263).
    pub fn append_custom_marked(
        &mut self,
        custom_type: &str,
        data: Option<Value>,
        startup_bookkeeping: bool,
    ) -> Value {
        let mut entry = self.base_entry("custom");
        entry.insert("customType".to_owned(), Value::from(custom_type));
        if let Some(data) = data {
            entry.insert("data".to_owned(), data);
        }
        if startup_bookkeeping {
            entry.insert("startupBookkeeping".to_owned(), Value::Bool(true));
        }
        let entry = Value::Object(entry);
        self.append_entry(entry.clone());
        entry
    }

    pub fn append_custom_message(
        &mut self,
        custom_type: &str,
        content: Value,
        display: bool,
        details: Option<Value>,
    ) -> Value {
        self.append_custom_message_with_recovery(custom_type, content, display, details, None)
    }

    /// `appendCustomMessageEntry` with its `recoveryOwner` (journal only; record bytes unchanged).
    pub fn append_custom_message_with_recovery(
        &mut self,
        custom_type: &str,
        content: Value,
        display: bool,
        details: Option<Value>,
        recovery_owner: Option<&crate::session_recovery_identity::RecoveryCarrier>,
    ) -> Value {
        let mut entry = self.base_entry("custom_message");
        entry.insert("customType".to_owned(), Value::from(custom_type));
        entry.insert("content".to_owned(), content);
        entry.insert("display".to_owned(), Value::from(display));
        if let Some(details) = details {
            entry.insert("details".to_owned(), details);
        }
        let entry = Value::Object(entry);
        self.append_entry_owned_by(entry.clone(), recovery_owner);
        entry
    }

    pub fn append_label(&mut self, target_id: &str, label: Option<&str>) -> Result<Value, String> {
        if !self.by_id.contains_key(target_id) {
            return Err(format!("Entry {target_id} not found"));
        }
        let mut entry = self.base_entry("label");
        entry.insert("targetId".to_owned(), Value::from(target_id));
        match label {
            Some(label) => entry.insert("label".to_owned(), Value::from(label)),
            None => entry.insert("label".to_owned(), Value::Null),
        };
        let entry = Value::Object(entry);
        self.append_entry(entry.clone());
        Ok(entry)
    }

    pub fn append_session_info(&mut self, name: Option<&str>) -> Value {
        let mut entry = self.base_entry("session_info");
        if let Some(name) = name {
            let sanitized: String = name
                .split(['\r', '\n'])
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            entry.insert("name".to_owned(), Value::from(sanitized.trim()));
        }
        let entry = Value::Object(entry);
        self.append_entry(entry.clone());
        entry
    }

    pub fn cwd(&self) -> &str {
        &self.cwd
    }

    /// senpi `getEntryCount`: the maintained non-header entry count without loading or
    /// materializing history.
    pub fn get_entry_count(&self) -> usize {
        self.full_entry_count
    }

    pub fn session_dir(&self) -> &str {
        &self.session_dir
    }

    pub fn home_session_dir(&self) -> &str {
        self.home_session_dir
            .as_deref()
            .unwrap_or(&self.session_dir)
    }

    /// Called right after opening a picked session (`/resume`, `--resume`): when its file lives in
    /// another app's registered store, this folder's own session dir stays the home for listing
    /// and new sessions (omo-desktop-app#8097).
    pub async fn adopt_home_session_dir(&mut self) {
        if !crate::shared_session_stores::is_shared_session_store_dir(&self.session_dir, None) {
            return;
        }
        let home = get_default_session_dir_path(&self.cwd, &get_agent_dir());
        if self.persist {
            let _ = tokio::fs::create_dir_all(&home).await;
        }
        self.home_session_dir = Some(home);
    }

    fn move_to_home_session_dir(&mut self) -> String {
        let dir = self.home_session_dir().to_owned();
        self.session_dir = dir.clone();
        self.home_session_dir = None;
        dir
    }

    pub fn uses_default_session_dir(&self) -> bool {
        self.home_session_dir() == get_default_session_dir_path(&self.cwd, &get_agent_dir())
    }

    /// Give an unclaimed in-memory session its first file without rebuilding or changing identity.
    pub async fn enable_persistence(&mut self) -> Result<(), String> {
        if self.persist {
            return Ok(());
        }
        let dir = get_default_session_dir_path(&self.cwd, &get_agent_dir());
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| e.to_string())?;
        self.finish_enable_persistence(dir)
    }

    /// Synchronous counterpart for `AgentSessionRuntime::persist_session`.
    pub fn enable_persistence_sync(&mut self) -> Result<(), String> {
        if self.persist {
            return Ok(());
        }
        let dir = get_default_session_dir_path(&self.cwd, &get_agent_dir());
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        self.finish_enable_persistence(dir)
    }

    fn finish_enable_persistence(&mut self, dir: String) -> Result<(), String> {
        let timestamp = self
            .file_entries
            .first()
            .and_then(|h| h.get("timestamp"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .replace([':', '.'], "-");
        let path = Path::new(&dir)
            .join(format!("{timestamp}_{}.jsonl", self.session_id))
            .to_string_lossy()
            .into_owned();
        crate::session_write_reservation::reserve_session_write(&path);
        self.session_dir = dir;
        self.session_file = Some(path);
        self.persist = true;
        self.ownership
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .persisted = true;
        self.sync_session_file_ownership();
        crate::session_write_reservation::register_session_writer(&self.writer_owner());
        Ok(())
    }

    /// Who may write this file now, from the same fold every persisted write is checked against.
    pub fn get_ownership(&self) -> crate::session_move::ownership::SessionOwnership {
        if !self.persist || self.session_file.is_none() {
            return crate::session_move::ownership::SessionOwnership::Writable;
        }
        crate::session_move::ownership::session_ownership(&self.file_entries)
    }

    pub fn is_archived(&self) -> bool {
        self.archived_cache
    }

    pub fn get_settled(&self) -> crate::session_settled::SessionSettled {
        self.settled_cache.clone()
    }

    fn note_session_flags(&mut self, entry: &Value) {
        if let Some(archived) = crate::session_archived::archived_flag_of(entry, &self.session_id) {
            self.archived_cache = archived;
        }
        if let Some(settled) = crate::session_settled::settled_state_of(entry, &self.session_id) {
            self.settled_cache = settled;
        }
    }

    fn header_line_for_store(&self) -> String {
        self.file_entries
            .iter()
            .find(|e| entry_type(e) == "session")
            .map(|h| serialize_entry(&self.materialize_for_write(h)))
            .unwrap_or_else(|| "{}".to_owned())
    }

    fn stored_entries_for_store(&self, entries: &[Value]) -> Vec<maho_agent::durable::StoredEntry> {
        entries
            .iter()
            .filter(|e| entry_type(e) != "session")
            .map(|e| {
                let id = e.get("id").and_then(Value::as_str).unwrap_or_default();
                maho_agent::durable::StoredEntry {
                    key: crate::session_store::durable_binding::store_key_of(id),
                    line: serialize_entry(&self.materialize_for_write(e)),
                }
            })
            .collect()
    }

    /// S20b: binds this session to the durable store. From here every write commits to the store
    /// first and the JSONL is its projection.
    pub async fn bind_durable_store(
        &mut self,
        binding: crate::session_store::durable_binding::DurableStoreBinding,
    ) -> Result<(), String> {
        let Some(session_file) = self.session_file.clone() else {
            return Err(
                "only a persisted session with a file path can be bound to the durable store"
                    .to_owned(),
            );
        };
        if !self.persist {
            return Err(
                "only a persisted session with a file path can be bound to the durable store"
                    .to_owned(),
            );
        }
        self.bind_pending = true;
        self.bind_raced = false;
        let listeners = Arc::clone(&self.projection_warning_listeners);
        let warn: crate::session_store::durable_binding::ProjectionWarnCallback =
            Arc::new(move |warning| {
                let cbs = listeners
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                for cb in cbs {
                    cb(warning.clone());
                }
            });
        let hooks = Arc::new(SessionManagerProjectionHooks {
            write_fence: Arc::clone(&self.write_fence),
            ownership: Arc::clone(&self.ownership),
            pending_capture: Arc::clone(&self.pending_projection_capture),
            captures_transcript_base: self.captures_transcript_base,
        });
        let opened = crate::session_store::durable_binding::DurableSessionBinding::open(
            binding,
            &session_file,
            &self.session_id,
            &self.header_line_for_store(),
            warn,
            hooks,
        )
        .await;
        self.bind_pending = false;
        let (session, reprojected) = opened?;
        if self.session_file.as_deref() != Some(session_file.as_str()) {
            return Err(format!(
                "the session moved to another file while it was being bound: {session_file} was not bound"
            ));
        }
        if self.bind_raced {
            session.commit_rewrite(
                &self.header_line_for_store(),
                self.stored_entries_for_store(&self.file_entries),
            )?;
            if reprojected {
                session.mark_projection_stale(&session_file)?;
            }
        } else if reprojected {
            self.reload_from_disk()?;
        }
        self.durable = Some(session);
        Ok(())
    }

    pub async fn settle_durable_projection(&self) {
        if let Some(durable) = &self.durable {
            durable.settled().await;
        }
    }

    pub fn on_projection_warning(
        &self,
        listener: crate::session_store::durable_binding::ProjectionWarnCallback,
    ) {
        self.projection_warning_listeners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(listener);
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn session_file(&self) -> Option<&str> {
        self.session_file.as_deref()
    }

    pub fn is_persisted(&self) -> bool {
        self.persist
    }

    pub fn is_flushed(&self) -> bool {
        self.flushed
    }

    pub fn leaf_id(&self) -> Option<&str> {
        self.leaf_id.as_deref()
    }

    pub fn usage_totals(&self) -> &UsageTotals {
        &self.usage_totals
    }

    pub fn extension_usage_totals(&self) -> Value {
        let totals = self.usage_totals();
        serde_json::json!({
            "input": totals.input,
            "output": totals.output,
            "cacheRead": totals.cache_read,
            "cacheWrite": totals.cache_write,
            "cost": totals.cost,
            "latestCacheHitRate": totals.latest_cache_hit_rate,
        })
    }

    /// Exposes the resident store for out-of-band string lifecycles such as the agent's runtime
    /// message state (tokenized while idle, hydrated per turn).
    pub fn resident_store(&self) -> &crate::session_resident_store::ResidentStringStore {
        &self.resident_store
    }

    pub fn resident_store_stats(&self) -> crate::session_resident_store::ResidentStoreStats {
        self.resident_store.stats()
    }

    fn load_full_history_entries(&self) -> Vec<Value> {
        let mut entries = Vec::new();
        self.visit_full_history(&mut |entry| {
            entries.push(entry);
            std::ops::ControlFlow::Continue(())
        });
        entries
    }

    /// Visits the whole persisted history (header included) until `visit` breaks, holding one entry
    /// at a time.
    fn visit_full_history(&self, visit: &mut dyn FnMut(Value) -> std::ops::ControlFlow<()>) {
        match &self.session_file {
            Some(session_file) => visit_entries_in_file(session_file, &mut |entry| {
                visit(self.call_keys.strip(entry))
            }),
            None => {
                let _ = self
                    .file_entries
                    .iter()
                    .try_for_each(|entry| visit(entry.clone()));
            }
        }
    }

    /// The first entry of the persisted history whose `id` is `id`, without holding the others.
    fn find_in_full_history(&self, id: &Value) -> Option<Value> {
        let mut found = None;
        self.visit_full_history(&mut |entry| {
            if entry.get("id") == Some(id) {
                found = Some(entry);
                return std::ops::ControlFlow::Break(());
            }
            std::ops::ControlFlow::Continue(())
        });
        found
    }

    /// Materializes an entry for a write, recovering from the JSONL when the store no longer holds a
    /// string: the resident store is a bounded cache and `release_blobs_dir_unless_shared` may have
    /// dropped its directory, and a write that fell back to the token would persist it as the text.
    /// Borrows rows without resident tokens or out-of-band call keys.
    fn materialize_for_write<'a>(&self, entry: &'a Value) -> std::borrow::Cow<'a, Value> {
        let materialized = match self.resident_store.materialize_cow(entry) {
            std::borrow::Cow::Owned(mat)
                if crate::session_resident_store::contains_resident_token(&mat) =>
            {
                let missing = std::cell::Cell::new(false);
                let recovered = self.resident_store.materialize_with(
                    &mat,
                    Some(&|_| {
                        missing.set(true);
                        None
                    }),
                );
                if missing.get() {
                    std::borrow::Cow::Owned(self.materialize_entry(entry))
                } else {
                    std::borrow::Cow::Owned(recovered)
                }
            }
            materialized => materialized,
        };
        self.call_keys.decorate_cow(materialized)
    }

    fn materialize_entry(&self, entry: &Value) -> Value {
        let missing = std::cell::Cell::new(false);
        let materialized = self.resident_store.materialize_with(
            entry,
            Some(&|_| {
                missing.set(true);
                None
            }),
        );
        // The resident store is a bounded cache; the JSONL stays authoritative for an evicted blob.
        if missing.get()
            && self.session_file.is_some()
            && let Some(persisted) = entry.get("id").and_then(|id| self.find_in_full_history(id))
        {
            return persisted;
        }
        materialized
    }

    /// The resident mirror's entries, materialized; after a compaction trim this is the bounded
    /// post-compaction view rather than the full history.
    /// Materialized once per mutation and shared by `get_tree` calls, which borrow the same `Arc`.
    fn compact_entries(&self) -> Arc<Vec<Value>> {
        let mut cache = self
            .entries_cache
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cached) = cache.as_ref() {
            return Arc::clone(cached);
        }
        let entries = self
            .file_entries
            .iter()
            .filter(|entry| entry_type(entry) != "session");
        let materialized = Arc::new(
            crate::session_entry_materializer::materialize_session_entries(
                entries,
                &self.resident_store,
                || self.load_full_history_entries(),
                |_| {},
            ),
        );
        *cache = Some(Arc::clone(&materialized));
        materialized
    }

    pub fn header(&self) -> Option<Value> {
        self.file_entries
            .iter()
            .find(|entry| entry_type(entry) == "session")
            .map(|header| self.resident_store.materialize(header))
    }

    /// The entries appended after the first `skip` of the full history, materialized from the
    /// resident tail. `None` when `skip` exceeds the history or the tail no longer holds every
    /// entry after it (a compaction trim dropped some), so callers fall back to `entries()`.
    pub fn entries_after(&self, skip: usize) -> Option<Vec<Value>> {
        Some(
            self.resident_entries_after(skip)?
                .into_iter()
                .map(|entry| self.materialize_entry(entry))
                .collect(),
        )
    }

    /// `entries_after(skip)` before materialization: the resident entries it would materialize.
    fn resident_entries_after(&self, skip: usize) -> Option<Vec<&Value>> {
        if self.mirror_trimmed && skip < self.trimmed_entry_count {
            return None;
        }
        let count = self.full_entry_count.checked_sub(skip)?;
        let mut resident: Vec<&Value> = self
            .file_entries
            .iter()
            .filter(|entry| entry_type(entry) != "session")
            .collect();
        let start = resident.len().checked_sub(count)?;
        Some(resident.split_off(start))
    }

    /// Folds the whole history (every branch, append order, like `entries()`) without keeping a
    /// full-history view (senpi#2537): the history is read once per load, later calls fold only the
    /// entries appended since. See `HistoryReducer` for the reducer contract.
    pub fn reduce_history<S: Clone + Send + 'static>(
        &self,
        reducer: &'static crate::session_history_reduce::HistoryReducer<S>,
    ) -> S {
        self.history_reductions
            .reduce(reducer, &ManagerHistory(self))
    }

    fn appended_since(&self, count: usize) -> Option<Vec<Value>> {
        if count < self.verbatim_from_count {
            return None;
        }
        let wanted = self.full_entry_count.checked_sub(count)?;
        let missing = std::cell::Cell::new(false);
        let mut appended = Vec::new();
        for entry in self.file_entries.iter().rev() {
            if appended.len() >= wanted || entry_type(entry) == "session" {
                break;
            }
            appended.push(self.resident_store.materialize_with(
                entry,
                Some(&|_| {
                    missing.set(true);
                    None
                }),
            ));
        }
        if missing.get() || appended.len() < wanted {
            return None;
        }
        appended.reverse();
        Some(appended)
    }

    /// The entries of `entries()` that `keep` accepts, in the same order, each materialized only for
    /// its own visit, so a scan never holds a copy of the whole history. `keep` sees the resident
    /// form, where strings of 32 KiB and more are tokens: it must read only short identifying fields
    /// (`type`, `customType`, `id`, `message.role`).
    pub fn for_each_entry(&self, keep: &dyn Fn(&Value) -> bool, visit: &mut dyn FnMut(Value)) {
        if self.mirror_trimmed && self.session_file.is_some() {
            self.visit_full_history(&mut |entry| {
                if entry_type(&entry) != "session" && keep(&entry) {
                    visit(self.resident_store.materialize(&entry));
                }
                std::ops::ControlFlow::Continue(())
            });
            return;
        }
        for entry in &self.file_entries {
            if entry_type(entry) != "session" && keep(entry) {
                visit(self.materialize_entry(entry));
            }
        }
    }

    /// `for_each_entry` newest first, until `visit` returns `Break`: the same source (the session
    /// file when the mirror is trimmed, else the mirror) walked backwards, materializing only the
    /// entries visited.
    pub fn for_each_entry_rev(
        &self,
        keep: &dyn Fn(&Value) -> bool,
        visit: &mut dyn FnMut(Value) -> std::ops::ControlFlow<()>,
    ) {
        if self.mirror_trimmed && self.session_file.is_some() {
            let mut kept = Vec::new();
            self.visit_full_history(&mut |entry| {
                if entry_type(&entry) != "session" && keep(&entry) {
                    kept.push(entry);
                }
                std::ops::ControlFlow::Continue(())
            });
            while let Some(entry) = kept.pop() {
                if visit(self.resident_store.materialize(&entry)).is_break() {
                    return;
                }
            }
            return;
        }
        for entry in self.file_entries.iter().rev() {
            if entry_type(entry) != "session"
                && keep(entry)
                && visit(self.materialize_entry(entry)).is_break()
            {
                return;
            }
        }
    }

    /// The entries of `entries()` whose `type` is one of `kinds`, in order. Bookkeeping readers
    /// (custom records, delivered notices) get them without materializing the rest of the history.
    pub fn entries_of_types(&self, kinds: &[&str]) -> Vec<Value> {
        let mut entries = Vec::new();
        self.for_each_entry(&|entry| kinds.contains(&entry_type(entry)), &mut |entry| {
            entries.push(entry)
        });
        entries
    }

    pub fn entries(&self) -> Vec<Value> {
        if self.mirror_trimmed && self.session_file.is_some() {
            return self
                .load_full_history_entries()
                .into_iter()
                .filter(|entry| entry_type(entry) != "session")
                .map(|entry| self.resident_store.materialize(&entry))
                .collect();
        }
        // PERF-DIVERGENCE(senpi session-manager.ts): upstream copies a list of shared entry objects;
        // the port filled the shared materialized view and cloned it, leaving a second full history
        // resident until the next append. The caller gets the only copy.
        self.materialize_refs(
            self.file_entries
                .iter()
                .filter(|entry| entry_type(entry) != "session"),
        )
    }

    /// Returns the index offset of non-header entries in `self.file_entries` when the mirror is
    /// untrimmed (or has no backing file) and contains at most a single `"session"` header at index 0.
    fn resident_header_offset(&self) -> Option<usize> {
        if self.mirror_trimmed && self.session_file.is_some() {
            return None;
        }
        if self.file_entries.len() == self.full_entry_count {
            Some(0)
        } else if self.file_entries.len() == self.full_entry_count + 1
            && self
                .file_entries
                .first()
                .is_some_and(|entry| entry_type(entry) == "session")
        {
            Some(1)
        } else {
            None
        }
    }

    /// When `mirror_trimmed` is active, entries appended after `trimmed_entry_count` live verbatim
    /// at the tail of `self.file_entries`. Returns the backing slice for `[start..end)` if the
    /// entire range lies within that post-trim tail.
    fn post_trim_tail_slice(&self, start: usize, end: usize) -> Option<&[Value]> {
        if start < self.trimmed_entry_count {
            return None;
        }
        let tail_len = self
            .full_entry_count
            .checked_sub(self.trimmed_entry_count)?;
        let tail_start = self.file_entries.len().checked_sub(tail_len)?;
        let file_start = tail_start + (start - self.trimmed_entry_count);
        let file_end = tail_start + (end - self.trimmed_entry_count);
        self.file_entries.get(file_start..file_end)
    }

    /// Materializes a single resident entry with the same eviction-repair and lost-token fallback
    /// as `materialize_refs` (`materialize_session_entries`).
    fn materialize_entry_repaired(&self, entry: &Value) -> Value {
        let missing = std::cell::Cell::new(false);
        let mut materialized = self.resident_store.materialize_with(
            entry,
            Some(&|_| {
                missing.set(true);
                None
            }),
        );
        if missing.get() {
            if self.session_file.is_some()
                && let Some(persisted) =
                    entry.get("id").and_then(|id| self.find_in_full_history(id))
            {
                return self.resident_store.materialize(&persisted);
            }
            crate::session_resident_store::replace_unresolved_tokens(&mut materialized);
        }
        materialized
    }

    /// Total non-header entry count in append order (alias of [`Self::get_entry_count`]).
    pub fn entry_count(&self) -> usize {
        self.full_entry_count
    }

    /// 0-based position of `id` in `entries()` (non-header append order).
    // PERF-DIVERGENCE(senpi session-manager.ts): resolves `since`/`before` cursors in O(1) via
    // `by_id` instead of materializing all entries and linearly scanning for `id`.
    pub fn entry_index(&self, id: &str) -> Option<usize> {
        if self.mirror_trimmed && self.session_file.is_some() {
            let tail_len = self
                .full_entry_count
                .saturating_sub(self.trimmed_entry_count);
            if tail_len > 0
                && let Some(tail_start) = self.file_entries.len().checked_sub(tail_len)
                && let Some(order) = self.entry_order(id)
                && order >= tail_start
                && order < self.file_entries.len()
            {
                return Some(self.trimmed_entry_count + (order - tail_start));
            }
            let mut non_header_idx = 0usize;
            let mut found = None;
            self.visit_full_history(&mut |entry| {
                if entry_type(&entry) != "session" {
                    if entry.get("id").and_then(Value::as_str) == Some(id) {
                        found = Some(non_header_idx);
                        return std::ops::ControlFlow::Break(());
                    }
                    non_header_idx += 1;
                }
                std::ops::ControlFlow::Continue(())
            });
            return found;
        }
        if let Some(offset) = self.resident_header_offset() {
            return self
                .entry_order(id)
                .and_then(|order| order.checked_sub(offset));
        }
        self.file_entries
            .iter()
            .filter(|entry| entry_type(entry) != "session")
            .position(|entry| entry.get("id").and_then(Value::as_str) == Some(id))
    }

    /// Materializes only the single non-header entry at `index` in `entries()`.
    // PERF-DIVERGENCE(senpi session-manager.ts): avoids cloning and rehydrating the entire session
    // when a caller only needs one entry by position.
    pub fn entry_at(&self, index: usize) -> Option<Value> {
        if index >= self.full_entry_count {
            return None;
        }
        if self.mirror_trimmed && self.session_file.is_some() {
            if let Some(slice) = self.post_trim_tail_slice(index, index + 1) {
                return slice
                    .first()
                    .map(|entry| self.materialize_entry_repaired(entry));
            }
            let mut non_header_idx = 0usize;
            let mut found = None;
            self.visit_full_history(&mut |entry| {
                if entry_type(&entry) != "session" {
                    if non_header_idx == index {
                        found = Some(self.resident_store.materialize(&entry));
                        return std::ops::ControlFlow::Break(());
                    }
                    non_header_idx += 1;
                }
                std::ops::ControlFlow::Continue(())
            });
            return found;
        }
        if let Some(offset) = self.resident_header_offset() {
            return self
                .file_entries
                .get(index + offset)
                .map(|entry| self.materialize_entry_repaired(entry));
        }
        self.file_entries
            .iter()
            .filter(|entry| entry_type(entry) != "session")
            .nth(index)
            .map(|entry| self.materialize_entry_repaired(entry))
    }

    /// Materializes only the non-header entries in `[start..end)` (clamped to `entry_count()`).
    // PERF-DIVERGENCE(senpi session-manager.ts): materializes and rehydrates only the requested
    // window instead of cloning the entire history for paged RPC reads and snapshots.
    pub fn entries_range(&self, start: usize, end: usize) -> Vec<Value> {
        let clamped_end = end.min(self.full_entry_count);
        if start >= clamped_end {
            return Vec::new();
        }
        if self.mirror_trimmed && self.session_file.is_some() {
            if let Some(slice) = self.post_trim_tail_slice(start, clamped_end) {
                return self.materialize_refs(slice);
            }
            let mut result = Vec::with_capacity(clamped_end - start);
            let mut non_header_idx = 0usize;
            self.visit_full_history(&mut |entry| {
                if entry_type(&entry) != "session" {
                    if non_header_idx >= clamped_end {
                        return std::ops::ControlFlow::Break(());
                    }
                    if non_header_idx >= start {
                        result.push(self.resident_store.materialize(&entry));
                    }
                    non_header_idx += 1;
                }
                std::ops::ControlFlow::Continue(())
            });
            return result;
        }
        if let Some(offset) = self.resident_header_offset() {
            return self.materialize_refs(&self.file_entries[start + offset..clamped_end + offset]);
        }
        self.materialize_refs(
            self.file_entries
                .iter()
                .filter(|entry| entry_type(entry) != "session")
                .skip(start)
                .take(clamped_end - start),
        )
    }

    /// Visits non-header entries in `[start..end)` in forward append order, materializing one
    /// entry at a time and stopping immediately when `visit` returns `ControlFlow::Break(())`.
    // PERF-DIVERGENCE(senpi session-manager.ts): streams bounded forward pages without
    // materializing entries past `limit` or `maxBytes`.
    pub fn for_each_entry_in_range(
        &self,
        start: usize,
        end: usize,
        visit: &mut dyn FnMut(Value) -> std::ops::ControlFlow<()>,
    ) {
        let clamped_end = end.min(self.full_entry_count);
        if start >= clamped_end {
            return;
        }
        if self.mirror_trimmed && self.session_file.is_some() {
            if let Some(slice) = self.post_trim_tail_slice(start, clamped_end) {
                for entry in slice {
                    if visit(self.materialize_entry_repaired(entry)).is_break() {
                        return;
                    }
                }
                return;
            }
            let mut non_header_idx = 0usize;
            self.visit_full_history(&mut |entry| {
                if entry_type(&entry) != "session" {
                    if non_header_idx >= clamped_end {
                        return std::ops::ControlFlow::Break(());
                    }
                    if non_header_idx >= start
                        && visit(self.resident_store.materialize(&entry)).is_break()
                    {
                        return std::ops::ControlFlow::Break(());
                    }
                    non_header_idx += 1;
                }
                std::ops::ControlFlow::Continue(())
            });
            return;
        }
        if let Some(offset) = self.resident_header_offset() {
            for entry in &self.file_entries[start + offset..clamped_end + offset] {
                if visit(self.materialize_entry_repaired(entry)).is_break() {
                    return;
                }
            }
            return;
        }
        for entry in self
            .file_entries
            .iter()
            .filter(|entry| entry_type(entry) != "session")
            .skip(start)
            .take(clamped_end - start)
        {
            if visit(self.materialize_entry_repaired(entry)).is_break() {
                return;
            }
        }
    }

    /// Visits non-header entries in `[start..end)` in reverse (newest-first) order, materializing
    /// one entry at a time and stopping immediately when `visit` returns `ControlFlow::Break(())`.
    // PERF-DIVERGENCE(senpi session-manager.ts): streams bounded backward pages (`tail` /
    // `get_snapshot`) without materializing entries outside the page or past `maxBytes`.
    pub fn for_each_entry_in_range_rev(
        &self,
        start: usize,
        end: usize,
        visit: &mut dyn FnMut(Value) -> std::ops::ControlFlow<()>,
    ) {
        let clamped_end = end.min(self.full_entry_count);
        if start >= clamped_end {
            return;
        }
        if self.mirror_trimmed && self.session_file.is_some() {
            if let Some(slice) = self.post_trim_tail_slice(start, clamped_end) {
                for entry in slice.iter().rev() {
                    if visit(self.materialize_entry_repaired(entry)).is_break() {
                        return;
                    }
                }
                return;
            }
            let mut window = Vec::with_capacity(clamped_end - start);
            let mut non_header_idx = 0usize;
            self.visit_full_history(&mut |entry| {
                if entry_type(&entry) != "session" {
                    if non_header_idx >= clamped_end {
                        return std::ops::ControlFlow::Break(());
                    }
                    if non_header_idx >= start {
                        window.push(entry);
                    }
                    non_header_idx += 1;
                }
                std::ops::ControlFlow::Continue(())
            });
            while let Some(entry) = window.pop() {
                if visit(self.resident_store.materialize(&entry)).is_break() {
                    return;
                }
            }
            return;
        }
        if let Some(offset) = self.resident_header_offset() {
            for entry in self.file_entries[start + offset..clamped_end + offset]
                .iter()
                .rev()
            {
                if visit(self.materialize_entry_repaired(entry)).is_break() {
                    return;
                }
            }
            return;
        }
        let window: Vec<&Value> = self
            .file_entries
            .iter()
            .filter(|entry| entry_type(entry) != "session")
            .skip(start)
            .take(clamped_end - start)
            .collect();
        for entry in window.into_iter().rev() {
            if visit(self.materialize_entry_repaired(entry)).is_break() {
                return;
            }
        }
    }

    /// Visits the same entries as `entries()`, in the same order, without materializing them:
    /// resident entries keep their spilled-string tokens. For readers that never look at large
    /// string content (types, roles, usage), so a footer refresh does not rehydrate the history.
    pub fn visit_history_unmaterialized(&self, visit: &mut dyn FnMut(&Value)) {
        self.visit_history_fields(None, visit);
    }

    /// `visit_history_unmaterialized` for a visitor that reads only short scalar fields (`type`,
    /// `customType`, `message.role`, ...) and the message fields named in `fields`: any other object
    /// or array may still be a packed token, so old entries are not parsed again for it. `None`
    /// restores every field.
    pub fn visit_history_fields(&self, fields: Option<&[&str]>, visit: &mut dyn FnMut(&Value)) {
        if self.mirror_trimmed && self.session_file.is_some() {
            self.visit_full_history(&mut |entry| {
                if entry_type(&entry) != "session" {
                    visit(&entry);
                }
                std::ops::ControlFlow::Continue(())
            });
            return;
        }
        for entry in &self.file_entries {
            if entry_type(entry) != "session" {
                let entry = match fields {
                    Some(fields) => {
                        crate::session_resident_store::with_unpacked_fields(entry, fields)
                    }
                    None => crate::session_resident_store::unpacked_entry(entry),
                };
                visit(&entry);
            }
        }
    }

    /// Whether `entries()` holds a `custom` entry of `custom_type`, read from the unmaterialized
    /// entries (`type` and `customType` are short fields), so the history is not copied.
    pub fn has_custom_entry(&self, custom_type: &str) -> bool {
        let mut found = false;
        self.visit_history_fields(Some(&[]), &mut |entry| {
            found = found
                || (entry_type(entry) == "custom"
                    && entry.get("customType").and_then(Value::as_str) == Some(custom_type));
        });
        found
    }

    /// `pick` of the `data` of the newest `custom` entry of `custom_type` for which `pick` returns
    /// `Some`: `entries_of_types(&["custom"])` scanned newest-first, without re-reading the session
    /// file when the mirror is trimmed. A trim drops only `message` entries (and the header), so the
    /// mirror still holds every `custom` entry of the history in file order with its persisted
    /// `data`; it rewrites only `parentId`, which this never exposes. Only candidates are
    /// materialized.
    pub fn find_latest_custom_data(
        &self,
        custom_type: &str,
        pick: &mut maho_ext_api::CustomDataPick<'_>,
    ) -> Option<Value> {
        self.file_entries.iter().rev().find_map(|entry| {
            if entry_type(entry) != "custom" {
                return None;
            }
            let stored = entry.get("customType")?;
            // A spilled type is compared on its materialized text below.
            if !crate::session_resident_store::contains_resident_token(stored)
                && stored.as_str() != Some(custom_type)
            {
                return None;
            }
            let entry = self.materialize_entry(entry);
            if entry.get("customType").and_then(Value::as_str) != Some(custom_type) {
                return None;
            }
            entry.get("data").and_then(&mut *pick)
        })
    }

    /// Index-only presence check: unlike `entry`, it never materializes the stored JSON.
    pub fn contains_entry(&self, id: &str) -> bool {
        self.by_id.contains_key(id)
    }

    pub fn entry(&self, id: &str) -> Option<Value> {
        if let Some(entry) = self
            .by_id
            .get(id)
            .and_then(|order| self.file_entries.get(*order))
        {
            return Some(self.materialize_entry(entry));
        }
        if self.mirror_trimmed && self.session_file.is_some() {
            return self
                .find_in_full_history(&Value::from(id))
                .map(|persisted| self.resident_store.materialize(&persisted));
        }
        None
    }

    pub fn leaf_entry(&self) -> Option<Value> {
        self.leaf_id.as_deref().and_then(|id| self.entry(id))
    }

    /// senpi `getChildren`: direct children of an entry.
    pub fn children(&self, parent_id: &str) -> Vec<Value> {
        self.file_entries
            .iter()
            .filter(|entry| {
                entry_type(entry) != "session"
                    && entry.get("parentId").and_then(Value::as_str) == Some(parent_id)
            })
            .map(|entry| crate::session_resident_store::unpacked_entry(entry).into_owned())
            .collect()
    }

    /// senpi `getMessageEntryPosition`: the append position of the persisted entry carrying this exact
    /// message. Native messages are values, so the runtime identity map becomes the latest entry whose
    /// materialized message equals `message`.
    pub fn message_entry_position(&self, message: &Value) -> Option<(String, usize)> {
        self.file_entries
            .iter()
            .enumerate()
            .rev()
            .find_map(|(order, entry)| {
                if entry_type(entry) != "message" {
                    return None;
                }
                // Cheap identity prefilter before materializing resident strings.
                if entry
                    .get("message")
                    .and_then(|stored| stored.get("timestamp"))
                    != message.get("timestamp")
                {
                    return None;
                }
                let materialized = self.materialize_entry(entry);
                (materialized.get("message") == Some(message))
                    .then(|| {
                        materialized
                            .get("id")
                            .and_then(Value::as_str)
                            .map(|id| (id.to_owned(), order))
                    })
                    .flatten()
            })
    }

    /// senpi `getEntryOrder`: the runtime/file append position of an entry.
    pub fn entry_order(&self, entry_id: &str) -> Option<usize> {
        self.by_id.get(entry_id).copied()
    }

    pub fn has_context_messages(&self) -> bool {
        self.has_branch_entry(|entry| match entry_type(entry) {
            "message" | "custom_message" | "compaction" => true,
            "branch_summary" => entry
                .get("summary")
                .and_then(Value::as_str)
                .is_some_and(|summary| !summary.is_empty()),
            _ => false,
        })
    }

    /// `has_context_messages` widened to every entry `session_entry_to_context_messages` projects
    /// a message for: a `configuration_update` entry (from [`Self::append_configuration_update`])
    /// emits a `configurationUpdate` context message, so a branch holding only one of those still
    /// carries context. Callers that must agree with `!current_context().messages.is_empty()`
    /// use this to get that answer without materializing the branch.
    pub fn has_context_messages_for_switch(&self) -> bool {
        self.has_branch_entry(|entry| match entry_type(entry) {
            "message" | "custom_message" | "compaction" | "configuration_update" => true,
            "branch_summary" => entry
                .get("summary")
                .and_then(Value::as_str)
                .is_some_and(|summary| !summary.is_empty()),
            _ => false,
        })
    }

    pub fn has_thinking_level_changes(&self) -> bool {
        self.has_branch_entry(|entry| entry_type(entry) == "thinking_level_change")
    }

    pub fn count_compactions(&self) -> usize {
        self.file_entries
            .iter()
            .filter(|entry| entry_type(entry) == "compaction")
            .count()
    }

    fn has_branch_entry(&self, predicate: impl Fn(&Value) -> bool) -> bool {
        self.resident_ancestors(self.leaf_entry_ref())
            .any(predicate)
    }

    /// The resident entry indexed for the current leaf.
    fn leaf_entry_ref(&self) -> Option<&Value> {
        self.leaf_id
            .as_deref()
            .and_then(|id| self.by_id.get(id))
            .and_then(|order| self.file_entries.get(*order))
    }

    /// `start` and its ancestors, newest-first, following `parentId` through `by_id`. Stops at the
    /// first revisited id, as `resident_path_refs` and `session_path_refs` do, so a `parentId`
    /// cycle (duplicate ids, where `by_id` keeps the later entry) ends the walk instead of looping
    /// forever under the session-manager lock.
    fn resident_ancestors<'a>(
        &'a self,
        start: Option<&'a Value>,
    ) -> impl Iterator<Item = &'a Value> + 'a {
        let mut visited = std::collections::HashSet::new();
        let mut current = start;
        std::iter::from_fn(move || {
            let entry = current.take()?;
            if let Some(id) = entry.get("id").and_then(Value::as_str)
                && !visited.insert(id)
            {
                return None;
            }
            current = entry
                .get("parentId")
                .and_then(Value::as_str)
                .and_then(|parent| self.by_id.get(parent))
                .and_then(|order| self.file_entries.get(*order));
            Some(entry)
        })
    }

    /// Id of the entry nearest the current leaf whose `type` is `kind` (and, when `role` is given,
    /// whose `message.role` matches), walking resident entries by reference via `parentId` the
    /// way `current_branch()` does, without materializing anything: `type`, `id`, `parentId` and
    /// `role` are short strings that are never externalized.
    pub fn latest_branch_entry_id_by_type(&self, kind: &str, role: Option<&str>) -> Option<String> {
        self.latest_branch_entry_by_type(kind, role)?
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_owned)
    }

    /// The resident entry `latest_branch_entry_id_by_type` reads its id from.
    fn latest_branch_entry_by_type(&self, kind: &str, role: Option<&str>) -> Option<&Value> {
        self.resident_ancestors(self.leaf_entry_ref())
            .find(|entry| {
                entry_type(entry) == kind
                    && role.is_none_or(|role| {
                        entry
                            .get("message")
                            .and_then(|message| message.get("role"))
                            .and_then(Value::as_str)
                            == Some(role)
                    })
            })
    }

    /// The newest entry of `current_branch()` whose `type` is `kind`, materializing only that
    /// entry: the walk of `latest_current_branch_entry_id`, with the same fallback to the
    /// materialized branch when the leaf is not indexed.
    pub fn latest_current_branch_entry_of_type(&self, kind: &str) -> Option<Value> {
        let leaf = self.leaf_id.as_deref()?;
        if self.entry_order(leaf).is_none() {
            return self
                .current_branch()
                .into_iter()
                .rev()
                .find(|entry| entry["type"] == kind);
        }
        self.latest_branch_entry_by_type(kind, None)
            .map(|entry| self.materialize_entry(entry))
    }

    /// `latest_branch_entry_id_by_type`, falling back to the materialized `current_branch()` when
    /// the leaf is not indexed (a trimmed mirror), so the result always equals
    /// `current_branch().iter().rev().find(..)`.
    pub fn latest_current_branch_entry_id(&self, kind: &str, role: Option<&str>) -> Option<String> {
        let leaf = self.leaf_id.as_deref()?;
        if self.entry_order(leaf).is_none() {
            return self
                .current_branch()
                .into_iter()
                .rev()
                .find(|entry| {
                    entry["type"] == kind
                        && role.is_none_or(|role| entry["message"]["role"] == role)
                })
                .and_then(|entry| entry["id"].as_str().map(str::to_owned));
        }
        self.latest_branch_entry_id_by_type(kind, role)
    }

    /// Walks the current branch newest-first, by reference via `parentId` exactly as
    /// `latest_branch_entry_id_by_type` and `current_branch_tail` do, materializing nothing, until
    /// `stop` returns `true` for a resident entry. Returns `false` without visiting anything when
    /// the leaf is set but not indexed (a trimmed mirror): `current_branch()` then comes from the
    /// full history and the caller must read that instead. A null leaf is an empty branch.
    pub fn walk_current_branch_from_leaf(&self, stop: &mut dyn FnMut(&Value) -> bool) -> bool {
        let Some(leaf) = self.leaf_id.as_deref() else {
            return true;
        };
        let Some(order) = self.entry_order(leaf) else {
            return false;
        };
        for entry in self.resident_ancestors(self.file_entries.get(order)) {
            if stop(&crate::session_resident_store::unpacked_entry(entry)) {
                break;
            }
        }
        true
    }

    /// Whether `current_branch()` holds an entry whose `id` (read as a string, `""` when absent)
    /// is `id`: the ext-api `has_entry` default, which compares `get_branch()` ids, without
    /// materializing the branch. Walks from the leaf by reference (`id` is never externalized)
    /// and falls back to the materialized branch when the leaf is not indexed.
    // PERF-DIVERGENCE(senpi session-manager.ts getBranch): upstream filters its in-memory branch;
    // the default `has_entry` copied and materialized the whole branch on each pending-reduction
    // `message_end`.
    pub fn current_branch_has_entry(&self, id: &str) -> bool {
        let matches = |entry: &Value| entry["id"].as_str().unwrap_or_default() == id;
        let mut found = false;
        if self.walk_current_branch_from_leaf(&mut |entry| {
            found = matches(entry);
            found
        }) {
            return found;
        }
        self.current_branch().iter().any(matches)
    }

    /// A resident entry visited by `walk_current_branch_from_leaf`, materialized exactly as
    /// `current_branch_tail` materializes it (recovered from the JSONL when a string is gone).
    pub fn materialize_branch_entry(&self, entry: &Value) -> Value {
        self.materialize_entry(entry)
    }

    /// The newest suffix of `current_branch()` plus the TRUE branch length, without materializing
    /// the whole branch: walks resident entries by reference from the leaf via `parentId`,
    /// materializing only the suffix. The suffix holds at least `min_entries` entries (or the whole
    /// branch) and extends further back until `satisfied` (called on each materialized entry,
    /// newest-first) has returned `true` once. Falls back to the materialized branch when the leaf
    /// is not indexed, so the result always equals the matching suffix of `current_branch()`.
    pub fn current_branch_tail(
        &self,
        min_entries: usize,
        satisfied: &mut dyn FnMut(&Value) -> bool,
    ) -> (usize, Vec<Value>) {
        let Some(leaf) = self.leaf_id.as_deref() else {
            return (0, Vec::new());
        };
        let Some(order) = self.entry_order(leaf) else {
            let mut branch = self.current_branch();
            let len = branch.len();
            let mut start = len;
            let mut done = false;
            while start > 0 && (len - start < min_entries || !done) {
                start -= 1;
                if !done {
                    done = satisfied(&branch[start]);
                }
            }
            return (len, branch.split_off(start));
        };
        let mut tail = Vec::new();
        let mut len = 0;
        let mut done = false;
        for entry in self.resident_ancestors(self.file_entries.get(order)) {
            len += 1;
            if tail.len() < min_entries || !done {
                let materialized = self.materialize_entry(entry);
                if !done {
                    done = satisfied(&materialized);
                }
                tail.push(materialized);
            }
        }
        tail.reverse();
        (len, tail)
    }

    /// The entries of `current_branch_tail(0, ..)` that `keep` accepts, where the walk stops at the
    /// newest kept entry for which `satisfied` returns `true` (the whole branch when none does).
    /// `keep` runs on the resident form before materializing, so it must read only fields a
    /// resident token never replaces (short identifiers such as `type` or `customType`); rejected
    /// entries are never materialized. Falls back to filtering `current_branch_tail` when the leaf
    /// is not indexed (a trimmed mirror), whose entries are then all materialized.
    pub fn current_branch_tail_where(
        &self,
        keep: &dyn Fn(&Value) -> bool,
        satisfied: &mut dyn FnMut(&Value) -> bool,
    ) -> Vec<Value> {
        let Some(leaf) = self.leaf_id.as_deref() else {
            return Vec::new();
        };
        let Some(order) = self.entry_order(leaf) else {
            let (_, tail) =
                self.current_branch_tail(0, &mut |entry| keep(entry) && satisfied(entry));
            return tail.into_iter().filter(keep).collect();
        };
        let mut tail = Vec::new();
        for entry in self.resident_ancestors(self.file_entries.get(order)) {
            // Callers read block fields in `keep` too, so it never sees the packed form.
            let entry = crate::session_resident_store::unpacked_entry(entry);
            if !keep(&entry) {
                continue;
            }
            let materialized = self.materialize_entry(&entry);
            let done = satisfied(&materialized);
            tail.push(materialized);
            if done {
                break;
            }
        }
        tail.reverse();
        tail
    }

    pub fn label(&self, id: &str) -> Option<&str> {
        self.labels_by_id.get(id).map(String::as_str)
    }

    pub fn label_timestamp(&self, id: &str) -> Option<&str> {
        self.label_timestamps_by_id.get(id).map(String::as_str)
    }

    pub fn session_name(&self) -> Option<&str> {
        self.session_name_cache.as_deref()
    }

    pub fn fork_provenance(&self) -> Option<maho_ext_api::ForkProvenance> {
        let header = self.header()?;
        let parent_session = header
            .get("parentSession")
            .and_then(Value::as_str)?
            .to_owned();
        if let Some(leaf_val) = header.get("forkedFromLeafId") {
            let inherited_through_entry_id = leaf_val.as_str().map(str::to_owned);
            return Some(maho_ext_api::ForkProvenance {
                parent_session,
                inherited_through_entry_id,
            });
        }
        // Old forks without the field: treat as fork only if parentSession is set and the parent
        // session file is readable; boundary = last entry id present in both; else no seeding.
        let resolved_parent = resolve_moved_session_path(&resolve_path(
            &parent_session,
            &parent_session,
            &PathInputOptions::default(),
        ));
        if !Path::new(&resolved_parent).exists() {
            return None;
        }
        let parent_entries = load_entries_from_file(&resolved_parent);
        if parent_entries.is_empty()
            || !parent_entries
                .iter()
                .any(|entry| entry_type(entry) == "session")
        {
            return None;
        }
        let parent_ids: std::collections::HashSet<&str> = parent_entries
            .iter()
            .filter(|e| entry_type(e) != "session")
            .filter_map(|e| e.get("id").and_then(Value::as_str))
            .collect();
        if parent_ids.is_empty() {
            return None;
        }
        let boundary = self.entries().iter().rev().find_map(|e| {
            let id = e.get("id").and_then(Value::as_str)?;
            if parent_ids.contains(id) {
                Some(id.to_owned())
            } else {
                None
            }
        })?;
        Some(maho_ext_api::ForkProvenance {
            parent_session,
            inherited_through_entry_id: Some(boundary),
        })
    }

    pub fn branch(&self, leaf_id: Option<&str>) -> Vec<Value> {
        if let Some(id) = leaf_id
            && !self.by_id.contains_key(id)
            && self.mirror_trimmed
            && self.session_file.is_some()
        {
            return build_session_path(&self.entries(), leaf_id);
        }
        self.materialize_refs(self.resident_path_refs(leaf_id))
    }

    /// senpi `getFullBranch(leafId)`: the root-to-`leaf_id` path over the whole persisted history,
    /// following each entry's own `parentId`. `branch` walks the resident mirror, which a
    /// compaction trim cuts to the latest window with `parentId` rewritten, so a fork read there
    /// would drop every earlier entry. Empty when `leaf_id` is in neither.
    pub fn full_branch(&self, leaf_id: &str) -> Vec<Value> {
        if !(self.mirror_trimmed && self.session_file.is_some()) {
            if !self.by_id.contains_key(leaf_id) {
                return Vec::new();
            }
            return self.branch(Some(leaf_id));
        }
        let entries = self.entries();
        if !entries
            .iter()
            .any(|entry| entry.get("id").and_then(Value::as_str) == Some(leaf_id))
        {
            return Vec::new();
        }
        build_session_path(&entries, Some(leaf_id))
    }

    /// The entries of `current_branch()` whose `type` is one of `kinds`, in branch order, materializing
    /// only those: the same result as filtering `current_branch()`, without building the shared
    /// materialized view of the whole history.
    pub fn current_branch_of_types(&self, kinds: &[&str]) -> Vec<Value> {
        if self.leaf_id.is_none() {
            return Vec::new();
        }
        self.materialize_refs(
            self.resident_path_refs(self.leaf_id.as_deref())
                .into_iter()
                .filter(|entry| kinds.contains(&entry_type(entry))),
        )
    }

    /// The entries of `branch(None)` after the one whose id is `after_id` (the whole path when
    /// `None`) whose `type` is one of `kinds`, in branch order; `None` when `after_id` is not on
    /// that path. Walks the resident path by reference and materializes only the returned entries.
    pub fn latest_branch_after_of_types(
        &self,
        after_id: Option<&str>,
        kinds: &[&str],
    ) -> Option<Vec<Value>> {
        let path = self.resident_path_refs(None);
        let position = |path: &[&Value], id: &str| {
            path.iter()
                .position(|entry| entry.get("id").and_then(Value::as_str) == Some(id))
        };
        let start = match after_id {
            None => 0,
            Some(id) => match position(&path[..], id) {
                Some(index) => index + 1,
                // Not on the walked path: answer from `branch(None)` itself, so a trimmed mirror
                // or an index that disagrees with it can never hide an entry it would return.
                None => {
                    let branch = self.branch(None);
                    let refs: Vec<&Value> = branch.iter().collect();
                    let start = position(&refs[..], id)? + 1;
                    return Some(
                        branch
                            .into_iter()
                            .skip(start)
                            .filter(|entry| kinds.contains(&entry_type(entry)))
                            .collect(),
                    );
                }
            },
        };
        Some(
            self.materialize_refs(
                path[start..]
                    .iter()
                    .copied()
                    .filter(|entry| kinds.contains(&entry_type(entry))),
            ),
        )
    }

    /// `session_path_refs` over the resident mirror (header excluded), walked through `by_id`.
    // PERF-DIVERGENCE(senpi session-manager.ts): upstream walks its byId map of entry objects; the port
    // used to materialize (and cache) every resident entry first. Walking the resident entries by
    // reference reads only id/parentId, so callers materialize just the entries they return.
    fn resident_path_refs(&self, leaf_id: Option<&str>) -> Vec<&Value> {
        let lookup = |id: &str| {
            self.by_id
                .get(id)
                .and_then(|order| self.file_entries.get(*order))
        };
        let last = || {
            self.file_entries
                .iter()
                .rev()
                .find(|entry| entry_type(entry) != "session")
        };
        let mut leaf = match leaf_id {
            None => last(),
            Some("") => return Vec::new(),
            Some(id) => lookup(id).or_else(last),
        };
        let mut path = Vec::new();
        let mut visited = std::collections::HashSet::new();
        while let Some(current) = leaf {
            if let Some(id) = current.get("id").and_then(Value::as_str)
                && !visited.insert(id)
            {
                break;
            }
            path.push(current);
            leaf = current
                .get("parentId")
                .and_then(Value::as_str)
                .and_then(lookup);
        }
        path.reverse();
        path
    }

    /// Materializes resident entries, repairing any whose evicted strings are gone from the JSONL.
    fn materialize_refs<'a>(&self, refs: impl IntoIterator<Item = &'a Value>) -> Vec<Value> {
        crate::session_entry_materializer::materialize_session_entries(
            refs,
            &self.resident_store,
            || self.load_full_history_entries(),
            |_| {},
        )
    }

    /// Visits every entry on the current branch in root-to-leaf order without materializing
    /// spilled string payloads. Falls back to the full on-disk history (still unmaterialized) when
    /// the in-memory mirror is trimmed so pre-compaction branch entries are never missed.
    pub fn visit_branch_unmaterialized(&self, visit: &mut dyn FnMut(&Value)) {
        let Some(leaf_id) = self.leaf_id.as_deref() else {
            return;
        };
        if self.mirror_trimmed && self.session_file.is_some() {
            let full = self.load_full_history_entries();
            for entry in session_path_refs(&full, Some(leaf_id)) {
                visit(entry);
            }
            return;
        }
        for entry in self.resident_path_refs(Some(leaf_id)) {
            visit(&crate::session_resident_store::unpacked_entry(entry));
        }
    }

    /// senpi `getBranch()` with no argument: the path to the current leaf. A null leaf (after
    /// `reset_leaf`) is empty rather than the path of the last-appended entry.
    pub fn current_branch(&self) -> Vec<Value> {
        match self.leaf_id.as_deref() {
            Some(id) => self.branch(Some(id)),
            None => Vec::new(),
        }
    }

    pub(crate) fn current_branch_unmaterialized(&self) -> Vec<Value> {
        let Some(leaf_id) = self.leaf_id.as_deref() else {
            return Vec::new();
        };
        if self.mirror_trimmed && !self.by_id.contains_key(leaf_id) {
            return self.current_branch();
        }
        self.resident_path_refs(Some(leaf_id))
            .into_iter()
            .cloned()
            .collect()
    }

    pub(crate) fn current_context_settings(&self) -> ContextSettings {
        get_session_context_settings(
            &self.resident_path_refs(Some(self.leaf_id.as_deref().unwrap_or_default())),
        )
    }

    pub(crate) fn estimate_current_context_tokens(&self) -> u64 {
        if let Some(messages) = self.current_context_messages_unmaterialized() {
            return messages
                .iter()
                .map(|message| {
                    crate::compaction::compaction::estimate_tokens_resident(
                        message,
                        &self.resident_store,
                    )
                })
                .sum();
        }
        self.current_context()
            .messages
            .iter()
            .map(crate::compaction::compaction::estimate_tokens)
            .sum()
    }

    /// The context entries a transcript replay renders, visited unmaterialized in order, each with
    /// a materializer that returns that entry exactly as the materialized selection holds it.
    /// While the resident mirror holds every entry (`entries_after(0)` is `Some`) the selection is
    /// `current_context_entries()`; otherwise it is `build_context_entries(&entries(), leaf_id())`
    /// over the full on-disk history. The selection reads only `type`, `id`, `parentId` and
    /// `firstKeptEntryId`, which are never externalized, so selecting on the resident entries
    /// picks the same entries.
    // PERF-DIVERGENCE(senpi interactive-mode.ts renderSessionEntries): upstream reads its in-memory
    // context entries; the port used to materialize (and clone) every one of them, and to
    // materialize the whole resident history only to test `entries_after(0)`.
    pub fn visit_replay_context_entries(&self, visit: &mut ReplayEntryVisitor<'_>) {
        if self.resident_entries_after(0).is_some() {
            let materialize =
                |entry: &Value| self.materialize_refs(std::iter::once(entry)).remove(0);
            let path = self.resident_path_refs(Some(self.leaf_id.as_deref().unwrap_or_default()));
            for entry in context_entry_refs(path) {
                visit(entry, &materialize);
            }
            return;
        }
        if self.mirror_trimmed && self.session_file.is_some() {
            let all: Vec<Value> = self
                .load_full_history_entries()
                .into_iter()
                .filter(|entry| entry_type(entry) != "session")
                .collect();
            let materialize = |entry: &Value| self.resident_store.materialize(entry);
            for entry in context_entry_refs(session_path_refs(&all, self.leaf_id.as_deref())) {
                visit(entry, &materialize);
            }
            return;
        }
        let materialized = |entry: &Value| entry.clone();
        for entry in build_context_entries(&self.entries(), self.leaf_id.as_deref()) {
            visit(&entry, &materialized);
        }
    }

    /// senpi `buildContextEntries()`: compaction-aware entries from the current leaf.
    pub fn current_context_entries(&self) -> Vec<Value> {
        self.context_entries(Some(self.leaf_id.as_deref().unwrap_or_default()))
    }

    /// senpi `buildSessionContext()`: the LLM context from the current leaf (empty when null).
    pub fn current_context(&self) -> SessionContext {
        self.build_context(Some(self.leaf_id.as_deref().unwrap_or_default()))
    }

    /// `current_context().messages` before materialization: the same entries of the same resident
    /// path projected as they are held, resident tokens included. Materializing a returned message
    /// with the resident store gives the message `current_context()` builds, because the
    /// projection only copies the strings it reads into the message. `None` when the path holds an
    /// `omit-unsafe-v1` checkpoint, whose retained-message repair rewrites message content.
    // PERF-DIVERGENCE(senpi session-manager.ts): upstream builds the whole context; the admission
    // estimate reads text only from its trailing and image-bearing messages, so it hydrates those.
    pub fn current_context_messages_unmaterialized(&self) -> Option<Vec<Value>> {
        let path = self.resident_path_refs(Some(self.leaf_id.as_deref().unwrap_or_default()));
        if path
            .iter()
            .any(|entry| is_retained_message_checkpoint(entry))
        {
            return None;
        }
        Some(
            build_session_context_from_path(path, |selected| {
                selected
                    .into_iter()
                    .map(std::borrow::Cow::Borrowed)
                    .collect()
            })
            .messages,
        )
    }

    /// `current_context().model`: the same settings scan over the same resident path, without
    /// building (and materializing) the context messages.
    // PERF-DIVERGENCE(senpi session-manager.ts): upstream reads `buildSessionContext().model`; the model
    // settings scan reads only short fields, so this walks the path by reference and materializes nothing.
    pub fn current_context_model(&self) -> Option<(String, String)> {
        get_session_context_settings(
            &self.resident_path_refs(Some(self.leaf_id.as_deref().unwrap_or_default())),
        )
        .model
    }

    pub fn context_entries(&self, leaf_id: Option<&str>) -> Vec<Value> {
        self.materialize_refs(context_entry_refs(self.resident_path_refs(leaf_id)))
    }

    pub fn build_context(&self, leaf_id: Option<&str>) -> SessionContext {
        build_session_context_from_path(self.resident_path_refs(leaf_id), |selected| {
            self.materialize_refs(selected)
                .into_iter()
                .map(std::borrow::Cow::Owned)
                .collect()
        })
    }

    /// senpi `branch(branchFromId)` (a `None` target is `resetLeaf()`): move the leaf so the
    /// next append starts a new branch. An id unknown to the mirror triggers one reload from disk
    /// and is an error when still missing.
    pub fn set_leaf(&mut self, leaf_id: Option<&str>) -> Result<(), String> {
        let Some(id) = leaf_id else {
            self.reset_leaf();
            return Ok(());
        };
        if !self.by_id.contains_key(id) && self.session_file.is_some() {
            self.reload_from_disk()?;
        }
        if !self.by_id.contains_key(id) {
            return Err(format!("Entry {id} not found"));
        }
        self.unpack_entries();
        self.leaf_id = Some(id.to_owned());
        self.journal_leaf();
        Ok(())
    }

    /// senpi `resetLeaf`: the next append creates a new root entry (parentId = null).
    pub fn reset_leaf(&mut self) {
        self.leaf_id = None;
        self.journal_leaf();
    }

    /// senpi `branchWithSummary`: move the leaf to `branch_from_id` (None = root) and append a
    /// branch_summary there whose `fromId` is the abandoned leaf (or "root").
    pub fn branch_with_summary(
        &mut self,
        branch_from_id: Option<&str>,
        summary: &str,
        details: Option<Value>,
        usage: Option<Value>,
        from_hook: Option<bool>,
    ) -> Result<Value, String> {
        if let Some(id) = branch_from_id
            && !self.by_id.contains_key(id)
        {
            return Err(format!("Entry {id} not found"));
        }
        let from_id = self.leaf_id.clone().unwrap_or_else(|| "root".to_owned());
        self.unpack_entries();
        self.leaf_id = branch_from_id.map(str::to_owned);
        Ok(self.append_branch_summary(&from_id, summary, details, usage, from_hook))
    }

    /// senpi `createBranchedSession`: replace this manager's session with a new one holding only
    /// the root-to-`leaf_id` path. Label entries are dropped from the path (re-chaining the
    /// retained entries and any compaction `firstKeptEntryId` that pointed at one) and the
    /// resolved labels are re-appended at the tail. Returns the new session file when persisting.
    pub fn create_branched_session(&mut self, leaf_id: &str) -> Result<Option<String>, String> {
        let previous_session_file = self.session_file.clone();
        let path = self.full_branch(leaf_id);
        if path.is_empty() {
            return Err(format!("Entry {leaf_id} not found"));
        }
        self.transcript_file.reset();
        let mut path_without_labels: Vec<Value> = Vec::new();
        let mut replacement_by_label_id: HashMap<String, String> = HashMap::new();
        let mut pending_label_ids: Vec<String> = Vec::new();
        let mut path_parent_id = Value::Null;
        for mut entry in path {
            let id = entry
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if entry_type(&entry) == "label" {
                pending_label_ids.push(id);
                continue;
            }
            for label_id in pending_label_ids.drain(..) {
                replacement_by_label_id.insert(label_id, id.clone());
            }
            entry["parentId"] = path_parent_id;
            if entry_type(&entry) == "compaction"
                && let Some(replacement) = entry
                    .get("firstKeptEntryId")
                    .and_then(Value::as_str)
                    .and_then(|first_kept| replacement_by_label_id.get(first_kept))
            {
                entry["firstKeptEntryId"] = Value::from(replacement.clone());
            }
            path_parent_id = Value::from(id);
            path_without_labels.push(entry);
        }

        let new_session_id = create_session_id();
        let timestamp = now_iso_millis();
        let file_timestamp = timestamp.replace([':', '.'], "-");
        let new_session_file = Path::new(self.home_session_dir())
            .join(format!("{file_timestamp}_{new_session_id}.jsonl"))
            .to_string_lossy()
            .into_owned();
        let mut header = Map::new();
        header.insert("type".to_owned(), Value::from("session"));
        header.insert("version".to_owned(), Value::from(CURRENT_SESSION_VERSION));
        header.insert("id".to_owned(), Value::from(new_session_id.clone()));
        header.insert("timestamp".to_owned(), Value::from(timestamp));
        header.insert("cwd".to_owned(), Value::from(self.cwd.clone()));
        if self.persist
            && let Some(previous) = &previous_session_file
        {
            header.insert("parentSession".to_owned(), Value::from(previous.clone()));
        }

        let mut path_entry_ids: HashMap<String, Value> = path_without_labels
            .iter()
            .filter_map(|entry| {
                entry
                    .get("id")
                    .and_then(Value::as_str)
                    .map(|id| (id.to_owned(), Value::Null))
            })
            .collect();
        let mut labels_to_write: Vec<(String, String, Option<String>)> = self
            .labels_by_id
            .iter()
            .filter(|(target_id, _)| path_entry_ids.contains_key(*target_id))
            .map(|(target_id, label)| {
                (
                    target_id.clone(),
                    label.clone(),
                    self.label_timestamps_by_id.get(target_id).cloned(),
                )
            })
            .collect();
        // Map iteration order is unspecified; keep label entries in path order.
        let order: HashMap<&str, usize> = path_without_labels
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                entry
                    .get("id")
                    .and_then(Value::as_str)
                    .map(|id| (id, index))
            })
            .collect();
        labels_to_write.sort_by_key(|(target_id, _, _)| order.get(target_id.as_str()).copied());
        let mut parent_id = path_without_labels
            .last()
            .and_then(|entry| entry.get("id"))
            .cloned()
            .unwrap_or(Value::Null);
        let mut label_entries = Vec::new();
        for (target_id, label, label_timestamp) in labels_to_write {
            let id = generate_id(|candidate| path_entry_ids.contains_key(candidate));
            path_entry_ids.insert(id.clone(), Value::Null);
            label_entries.push(json!({
                "type": "label",
                "id": id,
                "parentId": parent_id,
                "timestamp": label_timestamp.unwrap_or_else(now_iso_millis),
                "targetId": target_id,
                "label": label,
            }));
            parent_id = Value::from(id);
        }

        let mut file_entries = vec![Value::Object(header)];
        file_entries.extend(path_without_labels);
        file_entries.extend(label_entries);

        if self.persist {
            crate::session_write_reservation::reserve_session_write(&new_session_file);
            self.release_blobs_dir_unless_shared();
            self.durable = None;
            self.session_id = new_session_id;
            self.move_to_home_session_dir();
            self.session_file = Some(new_session_file.clone());
            self.sync_session_file_ownership();
            self.check_session_hold()?;
            self.file_entries = file_entries;
            self.invalidate_entries_cache();
            // The new mirror holds the whole branch (senpi resets `mirrorTrimmed`/`trimmedIds`); a
            // trimmed flag would send whole-history readers to a file not written yet. With it
            // cleared, `build_index` also resets `verbatim_from_count`, `full_entry_count` and the
            // usage/settled/archived caches the trim had kept.
            self.mirror_trimmed = false;
            self.trimmed_entry_count = 0;
            self.build_index();
            // Defer the write to the first assistant response when the branch has none, matching
            // the new_session contract.
            let has_assistant = self.file_entries.iter().any(|entry| {
                entry_type(entry) == "message"
                    && entry
                        .get("message")
                        .and_then(|message| message.get("role"))
                        .and_then(Value::as_str)
                        == Some("assistant")
            });
            if has_assistant {
                self.rewrite_file();
                self.flushed = true;
            } else {
                self.flushed = false;
            }
            self.journal_replace();
            return Ok(Some(new_session_file));
        }

        self.file_entries = file_entries;
        self.invalidate_entries_cache();
        self.session_id = new_session_id;
        self.mirror_trimmed = false;
        self.trimmed_entry_count = 0;
        self.build_index();
        self.journal_replace();
        Ok(None)
    }

    /// senpi `getTree`: every root, with orphaned entries (broken parent chain) also returned as
    /// roots and children sorted by timestamp (oldest first). Built iteratively so deep sessions
    /// cannot overflow the stack.
    pub fn get_tree(&self) -> Vec<SessionTreeNode> {
        // PERF-DIVERGENCE(senpi session-manager.ts getTree): upstream reads shared entry objects; entries() deep-copied the whole materialized history, so this borrows the shared cached view unless the mirror is trimmed (then the full history is loaded as before). Same entries and order.
        let owned_entries;
        let shared_entries;
        let entries: &[Value] = if self.mirror_trimmed && self.session_file.is_some() {
            owned_entries = self.entries();
            &owned_entries
        } else {
            shared_entries = self.compact_entries();
            shared_entries.as_slice()
        };
        let index_by_id: HashMap<&str, usize> = entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                entry
                    .get("id")
                    .and_then(Value::as_str)
                    .map(|id| (id, index))
            })
            .collect();
        let mut children: Vec<Vec<usize>> = vec![Vec::new(); entries.len()];
        let mut roots = Vec::new();
        for (index, entry) in entries.iter().enumerate() {
            let id = entry.get("id").and_then(Value::as_str);
            match entry.get("parentId").and_then(Value::as_str) {
                Some(parent) if Some(parent) != id => match index_by_id.get(parent) {
                    Some(&parent_index) => children[parent_index].push(index),
                    None => roots.push(index),
                },
                _ => roots.push(index),
            }
        }
        for siblings in &mut children {
            siblings.sort_by_key(|&index| parse_entry_timestamp(&entries[index]));
        }
        let mut built: Vec<Option<SessionTreeNode>> = (0..entries.len()).map(|_| None).collect();
        let mut stack: Vec<(usize, bool)> =
            roots.iter().rev().map(|&index| (index, false)).collect();
        while let Some((index, expanded)) = stack.pop() {
            if expanded {
                let child_nodes = children[index]
                    .iter()
                    .filter_map(|&child| built[child].take())
                    .collect();
                let id = entries[index]
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                built[index] = Some(SessionTreeNode {
                    entry: entries[index].clone(),
                    children: child_nodes,
                    label: self.labels_by_id.get(id).cloned(),
                    label_timestamp: self.label_timestamps_by_id.get(id).cloned(),
                });
            } else {
                stack.push((index, true));
                stack.extend(children[index].iter().map(|&child| (child, false)));
            }
        }
        roots
            .iter()
            .filter_map(|&index| built[index].take())
            .collect()
    }
}

impl SessionManager {
    /// senpi `SessionManager.list(cwd, sessionDir)`: one project's sessions, newest first,
    /// filtered to sessions started in `cwd`; published partial rows are filtered the same way.
    /// Registered shared stores are added unless a custom session dir is given.
    pub fn list(
        cwd: &str,
        session_dir: Option<&str>,
        on_progress: Option<crate::session_discovery::SessionListProgress<'_>>,
    ) -> Vec<crate::session_discovery::SessionInfo> {
        Self::list_with(cwd, session_dir, &get_agent_dir(), on_progress)
    }

    fn list_with(
        cwd: &str,
        session_dir: Option<&str>,
        agent_dir: &str,
        mut on_progress: Option<crate::session_discovery::SessionListProgress<'_>>,
    ) -> Vec<crate::session_discovery::SessionInfo> {
        let options = PathInputOptions::default();
        let dir = session_dir
            .map(|dir| normalize_path(dir, &options))
            .unwrap_or_else(|| get_default_session_dir_with(cwd, agent_dir));
        let filter = session_dir_cwd_filter_with(cwd, &dir, agent_dir);
        let own_cwd = filter.matcher();
        let include =
            |session: &crate::session_discovery::SessionInfo| own_cwd.accepts(&session.cwd);
        let mut forward =
            |loaded: usize,
             total: usize,
             rows: Option<Vec<crate::session_discovery::SessionInfo>>| {
                if let Some(progress) = on_progress.as_deref_mut() {
                    progress(
                        loaded,
                        total,
                        rows.map(|rows| rows.into_iter().filter(|row| include(row)).collect()),
                    );
                }
            };
        let mut sessions: Vec<_> =
            crate::session_discovery::list_sessions_from_dir(&dir, Some(&mut forward), 0, None)
                .into_iter()
                .filter(|session| include(session))
                .collect();
        if filter.is_own_dir() {
            let listed: std::collections::HashSet<String> = sessions
                .iter()
                .flat_map(|s| [s.path.clone(), s.id.clone()])
                .collect();
            let shared =
                crate::shared_session_stores::list_shared_store_sessions(Some(agent_dir), |s| {
                    !s.cwd.is_empty()
                        && own_cwd.accepts(&s.cwd)
                        && !listed.contains(&s.path)
                        && !listed.contains(&s.id)
                });
            sessions.extend(shared);
        }
        sessions.sort_by_key(|session| std::cmp::Reverse(session.modified));
        sessions
    }

    /// senpi `SessionManager.listAll(sessionDir)`: every session in a custom dir, or across every
    /// project directory under the agent sessions dir, newest first.
    pub fn list_all(
        session_dir: Option<&str>,
        on_progress: Option<crate::session_discovery::SessionListProgress<'_>>,
    ) -> Vec<crate::session_discovery::SessionInfo> {
        let mut sessions = match session_dir {
            Some(dir) => crate::session_discovery::list_sessions_from_dir(
                &normalize_path(dir, &PathInputOptions::default()),
                on_progress,
                0,
                None,
            ),
            None => {
                let project_dirs: Vec<PathBuf> = std::fs::read_dir(get_sessions_dir())
                    .map(|entries| {
                        entries
                            .filter_map(Result::ok)
                            .map(|entry| entry.path())
                            .filter(|path| path.is_dir())
                            .collect()
                    })
                    .unwrap_or_default();
                let project_strs: std::collections::HashSet<String> = project_dirs
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect();
                let store_dirs: Vec<PathBuf> =
                    crate::shared_session_stores::shared_session_store_dirs(None)
                        .into_iter()
                        .filter(|d| !project_strs.contains(d))
                        .map(PathBuf::from)
                        .collect();
                let mut all_dirs = project_dirs.clone();
                all_dirs.extend(store_dirs.clone());
                let mut index_dirs = HashMap::with_capacity(all_dirs.len());
                for dir in &project_dirs {
                    index_dirs.insert(dir.clone(), None);
                }
                for dir in &store_dirs {
                    let summary_dir = crate::shared_session_stores::shared_store_summary_dir(
                        &dir.to_string_lossy(),
                        None,
                    );
                    index_dirs.insert(dir.clone(), Some(summary_dir));
                }
                let files = crate::session_discovery::session_files_newest_first(&all_dirs);
                let listed = crate::session_discovery::list_session_files_with_index_dirs(
                    &files,
                    Some(&index_dirs),
                    on_progress,
                    0,
                    files.len(),
                    crate::session_discovery::ALL_SESSION_LIST_PUBLISH_INTERVAL,
                );
                let store_set: std::collections::HashSet<PathBuf> =
                    store_dirs.into_iter().collect();
                let mut own_ids = std::collections::HashSet::new();
                let mut deduped = Vec::with_capacity(listed.len());
                for session in &listed {
                    let in_store = Path::new(&session.path)
                        .parent()
                        .is_some_and(|p| store_set.contains(p));
                    if !in_store {
                        own_ids.insert(session.id.clone());
                    }
                }
                for session in listed {
                    let in_store = Path::new(&session.path)
                        .parent()
                        .is_some_and(|p| store_set.contains(p));
                    if in_store && own_ids.contains(&session.id) {
                        continue;
                    }
                    deduped.push(session);
                }
                deduped
            }
        };
        sessions.sort_by_key(|session| std::cmp::Reverse(session.modified));
        sessions
    }
}

pub fn now_iso_millis() -> String {
    jiff::Timestamp::now()
        .strftime("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

pub fn serialize_entry(entry: &Value) -> String {
    serde_json::to_string(entry).unwrap_or_else(|_| "null".to_owned())
}

/// Appends one entry to a session file that exists. It never creates the file: a vanished one is rewritten whole by
/// the caller, not recreated here as a fragment holding only this entry.
fn append_line(session_file: &str, entry: &Value) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(session_file)?;
    // PERF-DIVERGENCE(senpi session-manager.ts): upstream appendFileSync builds the line once; the port allocated a second String via format!, this appends the newline to the serialized line. Bytes appended are identical.
    let mut line = serialize_entry(entry);
    line.push('\n');
    file.write_all(line.as_bytes())
}

/// Validates the `sessionRetentionDays` setting: unset means keep forever; negative, fractional,
/// non-finite or out-of-range numbers are rejected.
pub fn parse_retention_days(value: Option<f64>) -> Result<Option<u64>, String> {
    match value {
        None => Ok(None),
        Some(days)
            if days.is_finite() && days >= 1.0 && days.fract() == 0.0 && days <= 36_500.0 =>
        {
            Ok(Some(days as u64))
        }
        Some(days) => Err(format!(
            "Invalid sessionRetentionDays {days}: expected a whole number of days between 1 and 36500; sessions are not pruned"
        )),
    }
}

/// Deletes `*.jsonl` session files under `root` (the root itself and its direct project
/// directories) last modified more than `days` days before `now`. Symlinks are never followed,
/// `keep` is never deleted, and a session whose sidecar lock (`<file>.lock`) another process
/// holds is skipped.
// SAFETY-DIVERGENCE(packages/coding-agent/src/core/session-manager.ts): upstream never deletes session transcripts; mhc opt-in prunes idle *.jsonl older than `sessionRetentionDays` under the default sessions root, skipping symlinks, the open session and any session whose sidecar lock another process holds (no lock is ever taken on the session file itself, so Windows mandatory locks cannot break writes).
pub fn prune_sessions(
    root: &Path,
    days: u64,
    keep: &Path,
    now: std::time::SystemTime,
) -> std::io::Result<usize> {
    let Some(cutoff) = now.checked_sub(std::time::Duration::from_secs(days.saturating_mul(86_400)))
    else {
        return Ok(0);
    };
    let keep = std::fs::canonicalize(keep).unwrap_or_else(|_| keep.to_path_buf());
    let mut removed = 0;
    let mut dirs = vec![root.to_path_buf()];
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            dirs.push(entry.path());
        }
    }
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_file()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.ends_with(".jsonl.lock"))
            {
                collect_orphan_sidecar(&path);
                continue;
            }
            if !meta.is_file() || path.extension().is_none_or(|ext| ext != "jsonl") {
                continue;
            }
            if !meta.modified().is_ok_and(|modified| modified < cutoff) {
                continue;
            }
            if std::fs::canonicalize(&path).is_ok_and(|resolved| resolved == keep) {
                continue;
            }
            // Held across the delete so a session starting now cannot slip in between.
            let lock = match open_retention_lock(&path) {
                Ok(lock) => lock,
                Err(error) => {
                    if error.kind() != std::io::ErrorKind::WouldBlock {
                        crate::hidden_stdout_log::append_debug_note(&format!(
                            "session retention: cannot lock {}: {error}",
                            path.display()
                        ));
                    }
                    continue;
                }
            };
            // A session may have written between the scan and the lock; re-check under the lock.
            if !is_idle_since(&path, cutoff) {
                continue;
            }
            // Session first, then its sidecar, then the lock is released.
            match std::fs::remove_file(&path) {
                Ok(()) => {
                    removed += 1;
                    lock.unlink_sidecar();
                }
                Err(error) => crate::hidden_stdout_log::append_debug_note(&format!(
                    "session retention: cannot remove {}: {error}",
                    path.display()
                )),
            }
            drop(lock);
        }
    }
    Ok(removed)
}

/// Whether `path` is a regular file (not a symlink) last modified before `cutoff`.
fn is_idle_since(path: &Path, cutoff: std::time::SystemTime) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.modified().is_ok_and(|modified| modified < cutoff))
}

/// Removes a `*.jsonl.lock` sidecar whose session file is gone (for example after a crash), but
/// only while holding a verified lock on it, so a live session's sidecar is never touched.
fn collect_orphan_sidecar(sidecar: &Path) {
    let Some(session) = sidecar.to_str().and_then(|path| path.strip_suffix(".lock")) else {
        return;
    };
    let session = Path::new(session);
    if std::fs::symlink_metadata(session).is_ok() {
        return;
    }
    let Ok(lock) = open_retention_lock(session) else {
        return;
    };
    if std::fs::symlink_metadata(session).is_err() {
        lock.unlink_sidecar();
    }
}

/// Startup retention: prunes the default sessions root when `sessionRetentionDays` is a valid
/// whole number of 1..=36500 days. Returns a warning for an invalid value or a failed prune.
pub fn prune_sessions_at_startup(setting: Option<f64>, keep: Option<&str>) -> Option<String> {
    let days = match parse_retention_days(setting) {
        Ok(Some(days)) => days,
        Ok(None) => return None,
        Err(message) => return Some(message),
    };
    let root = Path::new(&get_agent_dir()).join("sessions");
    let keep = keep.unwrap_or_default();
    match prune_sessions(&root, days, Path::new(keep), std::time::SystemTime::now()) {
        Ok(count) => crate::hidden_stdout_log::append_debug_note(&format!(
            "session retention pruned {count} session file(s) older than {days} day(s)"
        )),
        Err(error) => {
            let message = format!("Session retention failed for {}: {error}", root.display());
            crate::hidden_stdout_log::append_debug_note(&message);
            return Some(message);
        }
    }
    None
}

pub fn sessions_dir() -> String {
    get_sessions_dir()
}

pub fn seek_end_of_file(file: &mut std::fs::File) -> std::io::Result<u64> {
    file.seek(SeekFrom::End(0))
}

struct ManagerHistory<'a>(&'a SessionManager);

impl crate::session_history_reduce::HistorySource for ManagerHistory<'_> {
    fn generation(&self) -> u64 {
        self.0.history_generation
    }

    fn count(&self) -> usize {
        self.0.full_entry_count
    }

    fn appended_since(&self, count: usize) -> Option<Vec<Value>> {
        self.0.appended_since(count)
    }

    fn visit_all(&self, visit: &mut dyn FnMut(Value)) {
        self.0.for_each_entry(&|_| true, visit);
    }

    fn visit_kept(&self, keep: &dyn Fn(&Value) -> bool, visit: &mut dyn FnMut(Value)) {
        self.0.for_each_entry(keep, visit);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrite_reports_a_lost_write_fence() {
        let dir = tempfile::tempdir().expect("session directory");
        let directory = dir.path().to_string_lossy();
        let mut manager = SessionManager::create(&directory, Some(&directory), None);
        manager.persist_header_now().expect("header");
        let path = manager.session_file().expect("session file").to_owned();
        let before = std::fs::read(&path).expect("session file");
        crate::session_write_fence::advance_session_fence(&path).expect("take over");

        manager.rewrite_file();
        assert!(manager.last_persistence_error().is_some());
        assert_eq!(std::fs::read(path).expect("session file"), before);
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn projection_replacement_updates_transcript_file_identity() {
        use maho_agent::durable::{
            DurableStore, DurableStoreOptions, StoreOperation, StoreWritePoint,
            create_memory_store_medium, open_memory_store,
        };

        let dir = tempfile::tempdir().expect("session directory");
        let directory = dir.path().to_string_lossy();
        let mut manager = SessionManager::create(&directory, Some(&directory), None);
        manager.captures_transcript_base = true;
        manager.persist_header_now().expect("header");
        let path = manager.session_file().expect("session file").to_owned();
        let original = manager
            .transcript_file
            .identity
            .clone()
            .expect("original identity");
        let (events, mut received) = tokio::sync::mpsc::unbounded_channel();
        let store = Arc::new(open_memory_store(
            create_memory_store_medium(),
            DurableStoreOptions {
                on_write_point: Some(Arc::new(move |point| {
                    if point
                        == (StoreWritePoint::Durable {
                            op: StoreOperation::Commit,
                        })
                    {
                        events.send(()).expect("event receiver");
                    }
                    Ok(())
                })),
            },
        ));
        store.claim(0, 1).await.expect("claim");
        manager
            .bind_durable_store(crate::session_store::durable_binding::DurableStoreBinding {
                store,
                epoch: 1,
                files: None,
            })
            .await
            .expect("bind");
        manager
            .durable
            .as_ref()
            .expect("binding")
            .commit_rewrite(&manager.header_line_for_store(), Vec::new())
            .expect("commit session");
        manager.begin_transcript_journal();
        while received.try_recv().is_ok() {}
        manager
            .durable
            .as_ref()
            .expect("binding")
            .mark_projection_stale(&path)
            .expect("stale");
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            received.recv().await.expect("stale marker committed");
            received.recv().await.expect("replacement committed");
            received.recv().await.expect("projection ledger committed");
        })
        .await
        .expect("projection deadline");
        let file = std::fs::File::open(&path).expect("replacement");
        let current = crate::session_file_identity::capture_file_identity(&file, &path)
            .expect("replacement identity");
        assert_ne!(current, original);
        assert!(manager.drain_transcript().iter().any(|transition| matches!(
            transition,
            crate::session_transcript_journal::TranscriptTransition::Persisted {
                persistence
            } if persistence.file_identity == current
        )));
        let snapshot = manager.begin_transcript_journal();
        assert!(snapshot.iter().any(|transition| matches!(
            transition,
            crate::session_transcript_journal::TranscriptTransition::Replace {
                base: Some(base)
            } if base.file_identity == current
        )));
        manager
            .durable
            .as_ref()
            .expect("binding")
            .mark_projection_stale(&path)
            .expect("stale again");
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            received.recv().await.expect("stale marker committed");
            received.recv().await.expect("replacement committed");
            received.recv().await.expect("projection ledger committed");
        })
        .await
        .expect("second projection deadline");
        let other = dir.path().join("external.jsonl");
        std::fs::write(&other, b"replacement\n").expect("external file");
        std::fs::rename(other, &path).expect("external replacement");
        let snapshot = manager.begin_transcript_journal();
        assert!(
            snapshot.iter().any(|transition| matches!(
                transition,
                crate::session_transcript_journal::TranscriptTransition::Unavailable { .. }
            )),
            "a superseded capture must not expose an old base"
        );
    }

    #[tokio::test]
    async fn old_projection_cannot_write_after_switching_sessions() {
        use maho_agent::durable::{
            DurableStore, DurableStoreOptions, create_memory_store_medium, open_memory_store,
        };

        let dir = tempfile::tempdir().expect("session directory");
        let directory = dir.path().to_string_lossy();
        let mut manager = SessionManager::create(&directory, Some(&directory), None);
        manager.persist_header_now().expect("header");
        let old_path = manager.session_file().expect("session file").to_owned();
        let store = Arc::new(open_memory_store(
            create_memory_store_medium(),
            DurableStoreOptions::default(),
        ));
        store.claim(0, 1).await.expect("claim");
        manager
            .bind_durable_store(crate::session_store::durable_binding::DurableStoreBinding {
                store,
                epoch: 1,
                files: None,
            })
            .await
            .expect("bind");
        let old_binding = Arc::clone(manager.durable.as_ref().expect("binding"));
        let (warnings, mut received) = tokio::sync::mpsc::unbounded_channel();
        manager.on_projection_warning(Arc::new(move |warning| {
            warnings.send(warning).expect("warning receiver");
        }));
        manager.new_session(None);
        let before = std::fs::read(&old_path).expect("old session file");
        old_binding
            .mark_projection_stale(&old_path)
            .expect("mark stale");
        let warning = tokio::time::timeout(std::time::Duration::from_secs(5), received.recv())
            .await
            .expect("projection warning deadline")
            .expect("projection warning");
        assert_eq!(warning.code, "EACCES");
        assert_eq!(std::fs::read(&old_path).expect("old session file"), before);
    }

    #[tokio::test]
    async fn projection_fence_failure_fences_the_session_writer() {
        use maho_agent::durable::{
            DurableStore, DurableStoreOptions, create_memory_store_medium, open_memory_store,
        };

        let dir = tempfile::tempdir().expect("session directory");
        let directory = dir.path().to_string_lossy();
        let mut manager = SessionManager::create(&directory, Some(&directory), None);
        manager.persist_header_now().expect("header");
        let path = manager.session_file().expect("session file").to_owned();
        let store = Arc::new(open_memory_store(
            create_memory_store_medium(),
            DurableStoreOptions::default(),
        ));
        store.claim(0, 1).await.expect("claim");
        manager
            .bind_durable_store(crate::session_store::durable_binding::DurableStoreBinding {
                store,
                epoch: 1,
                files: None,
            })
            .await
            .expect("bind");
        let (warnings, mut received) = tokio::sync::mpsc::unbounded_channel();
        manager.on_projection_warning(Arc::new(move |warning| {
            warnings.send(warning).expect("warning receiver");
        }));

        crate::session_write_fence::advance_session_fence(&path).expect("take over");
        manager
            .durable
            .as_ref()
            .expect("binding")
            .mark_projection_stale(&path)
            .expect("mark stale");
        let warning = tokio::time::timeout(std::time::Duration::from_secs(5), received.recv())
            .await
            .expect("projection warning deadline")
            .expect("projection warning");
        assert_eq!(warning.code, "EACCES");

        std::fs::remove_file(crate::session_write_fence::session_fence_file(&path))
            .expect("restore original fence token");
        let before = std::fs::read(&path).expect("original file");
        manager.append_custom("must-not-write", None);
        assert!(
            manager.take_write_error().is_some(),
            "writer remains fenced"
        );
        assert_eq!(std::fs::read(&path).expect("file"), before);
    }

    fn holder_record(manager: &SessionManager) -> std::path::PathBuf {
        Path::new(manager.session_file().expect("session file"))
            .parent()
            .expect("parent")
            .join("session-holders")
            .join(crate::schedule::runner_lease::encode_session_id(
                manager.session_id(),
            ))
            .join(format!("{}.json", std::process::id()))
    }

    #[test]
    fn persisted_manager_publishes_holder_before_first_flush_and_releases_on_drop() {
        // Given
        let dir = tempfile::tempdir().expect("session dir");
        let dir = dir.path().to_string_lossy();
        // When
        let manager = SessionManager::create(&dir, Some(&dir), None);
        let record = holder_record(&manager);
        // Then
        assert!(!Path::new(manager.session_file().expect("session file")).exists());
        let holder: Value = serde_json::from_slice(&std::fs::read(&record).expect("holder record"))
            .expect("holder JSON");
        assert_eq!(holder["pid"], std::process::id());
        assert!(
            holder["processStartedAtMs"]
                .as_u64()
                .is_some_and(|start| start > 0)
        );
        assert!(holder["bootAtMs"].as_u64().is_some_and(|boot| boot > 0));
        drop(manager);
        assert!(!record.exists());
    }

    #[test]
    fn switching_session_releases_old_holder_and_dispose_releases_new_holder() {
        // Given
        let dir = tempfile::tempdir().expect("session dir");
        let dir = dir.path().to_string_lossy();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        let old = holder_record(&manager);
        // When
        manager.new_session(None);
        // Then
        let new = holder_record(&manager);
        assert_ne!(old, new);
        assert!(!old.exists());
        assert!(new.exists());
        manager.dispose();
        assert!(!new.exists());
    }

    #[test]
    fn separate_managers_share_holder_until_the_last_writer_disposes() {
        // Given
        let dir = tempfile::tempdir().expect("session dir");
        let dir = dir.path().to_string_lossy();
        let mut first = SessionManager::create(&dir, Some(&dir), None);
        first.append_message(json!({"role":"assistant", "content":"ready", "timestamp":1}));
        let record = holder_record(&first);
        let mut second = SessionManager::open(
            first.session_file().expect("file"),
            Some(&dir),
            Some(&dir),
            None,
        )
        .expect("open");
        // When
        first.dispose();
        // Then
        assert!(record.exists());
        second.dispose();
        assert!(!record.exists());
    }

    fn header(id: &str, version: Option<i64>, cwd: &str) -> Value {
        let mut header = json!({
            "type": "session",
            "id": id,
            "timestamp": "2026-09-24T01:49:15.521Z",
            "cwd": cwd,
        });
        if let Some(version) = version {
            header["version"] = Value::from(version);
        }
        header
    }

    #[test]
    fn round_trips_a_session_file_byte_for_byte() {
        let lines = [
            r#"{"type":"session","version":3,"id":"01a0d11a-4780-7ed0-962e-cf60e634e699","timestamp":"2026-09-24T01:49:15.521Z","cwd":"/home/indo/piratetalk"}"#,
            r#"{"type":"message","id":"ab12cd34","parentId":null,"timestamp":"2026-09-24T01:49:16.000Z","message":{"role":"user","content":"hi","timestamp":1784935756000}}"#,
            r#"{"type":"message","id":"ef56ab78","parentId":"ab12cd34","timestamp":"2026-09-24T01:49:17.000Z","message":{"role":"assistant","content":[{"type":"text","text":"hello"}],"api":"anthropic","provider":"anthropic","model":"claude","usage":{"input":1,"output":2,"cacheRead":0,"cacheWrite":0,"cost":{"total":0.01}},"stopReason":"stop","timestamp":1784935757000,"unknownField":{"kept":true}}}"#,
            r#"{"type":"label","id":"99887766","parentId":"ef56ab78","timestamp":"2026-09-24T01:49:18.000Z","targetId":"ab12cd34","label":"start"}"#,
            r#"{"type":"custom","id":"11223344","parentId":"99887766","timestamp":"2026-09-24T01:49:19.000Z","customType":"demo","data":{"n":[1,2,3],"f":1.5}}"#,
        ];
        let content = format!("{}\n", lines.join("\n"));
        let entries = parse_session_entries(&content);
        assert_eq!(entries.len(), 5);
        let reserialized: String = entries
            .iter()
            .map(|entry| format!("{}\n", serialize_entry(entry)))
            .collect();
        assert_eq!(reserialized, content);
    }

    #[test]
    fn appending_after_a_read_invalidates_the_shared_entries_cache() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        manager.append_message(json!({ "role": "user", "content": "one", "timestamp": 1 }));
        assert_eq!(manager.entries().len(), 1);
        let second =
            manager.append_message(json!({ "role": "user", "content": "two", "timestamp": 2 }));
        let entries = manager.entries();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1]["id"], second["id"]);
        assert_eq!(
            manager.current_branch().last().map(|entry| &entry["id"]),
            Some(&second["id"])
        );
    }

    #[test]
    fn current_branch_tail_is_a_suffix_of_the_materialized_branch_with_its_true_length() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        assert_eq!(
            manager.current_branch_tail(3, &mut |_: &Value| true),
            (0, Vec::new())
        );
        manager.append_message(json!({ "role": "assistant", "content": "old", "timestamp": 1 }));
        for n in 0..6 {
            manager.append_message(
                json!({ "role": "user", "content": format!("u{n}"), "timestamp": n + 2 }),
            );
        }
        let full = manager.current_branch();
        assert_eq!(full.len(), 7);
        let (len, tail) = manager.current_branch_tail(2, &mut |_: &Value| true);
        assert_eq!((len, tail.as_slice()), (7, &full[5..]));
        // The tail extends past `min_entries` until the predicate (here: an assistant) is met.
        let (len, tail) = manager.current_branch_tail(2, &mut |entry: &Value| {
            entry["message"]["role"] == "assistant"
        });
        assert_eq!((len, tail.as_slice()), (7, full.as_slice()));
        let (len, tail) = manager.current_branch_tail(50, &mut |_: &Value| false);
        assert_eq!((len, tail), (7, full));
    }

    #[test]
    fn current_branch_tail_where_is_the_kept_part_of_the_stopping_tail() {
        type Stop<'a> = &'a dyn Fn(&Value) -> bool;
        fn filtered(manager: &SessionManager, keep: Stop<'_>, stop: Stop<'_>) -> Vec<Value> {
            let (_, tail) =
                manager.current_branch_tail(0, &mut |entry: &Value| keep(entry) && stop(entry));
            tail.into_iter().filter(keep).collect()
        }
        let keep = |entry: &Value| entry["message"]["role"] == "toolResult";
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        assert!(
            manager
                .current_branch_tail_where(&keep, &mut |_: &Value| true)
                .is_empty()
        );
        let large = "x".repeat(64 * 1024);
        for n in 0..4 {
            manager.append_message(
                json!({ "role": "user", "content": large.clone(), "timestamp": n }),
            );
            manager.append_message(json!({
                "role": "toolResult",
                "toolCallId": format!("c{n}"),
                "toolName": "todo",
                "content": [{ "type": "text", "text": large.clone() }],
                "details": { "n": n },
                "isError": false,
                "timestamp": n,
            }));
        }
        manager.append_message(json!({ "role": "assistant", "content": "done", "timestamp": 9 }));
        let stops: [Stop<'_>; 4] = [
            &|_: &Value| true,
            &|_: &Value| false,
            &|entry: &Value| entry["message"]["details"]["n"] == 1,
            &|entry: &Value| entry["message"]["details"]["n"] == 0,
        ];
        for mut stop in stops {
            let tail = manager.current_branch_tail_where(&keep, &mut stop);
            assert_eq!(tail, filtered(&manager, &keep, stop));
        }
        assert_eq!(
            manager
                .current_branch_tail_where(&keep, &mut |_: &Value| false)
                .len(),
            4
        );
        assert_eq!(
            manager
                .current_branch_tail_where(&keep, &mut |entry: &Value| {
                    entry["message"]["details"]["n"] == 1
                })
                .len(),
            3
        );
    }

    #[test]
    fn resident_branch_walks_stop_at_a_parent_cycle_like_current_branch() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        let message = |id: &str, parent: Value, role: &str| {
            json!({
                "type": "message",
                "id": id,
                "parentId": parent,
                "timestamp": "2026-12-13T00:00:00.000Z",
                "message": { "role": role, "content": id, "timestamp": 1 },
            })
        };
        manager.append_entry_raw(message("a", Value::Null, "user"));
        manager.append_entry_raw(message("b", json!("a"), "assistant"));
        // A duplicate id: `by_id` keeps this later `a`, whose parent `b` points back at it.
        manager.append_entry_raw(message("a", json!("b"), "user"));
        let full = manager.current_branch();
        assert_eq!(full.len(), 2);
        assert_eq!(
            manager.current_branch_tail(0, &mut |_: &Value| false),
            (full.len(), full.clone())
        );
        let mut walked = Vec::new();
        assert!(manager.walk_current_branch_from_leaf(&mut |entry| {
            walked.push(entry.clone());
            false
        }));
        walked.reverse();
        assert_eq!(walked, full);
        // Both walk the whole cycle: no entry matches.
        assert!(!manager.has_thinking_level_changes());
        assert_eq!(
            manager.latest_current_branch_entry_id("message", Some("system")),
            None
        );
        assert_eq!(
            manager.latest_current_branch_entry_id("message", Some("assistant")),
            Some("b".to_owned())
        );
    }

    #[test]
    fn replay_context_entries_materialize_to_the_old_selection() {
        let replay = |manager: &SessionManager| {
            let mut entries = Vec::new();
            manager.visit_replay_context_entries(&mut |entry, materialize| {
                entries.push(materialize(entry));
            });
            entries
        };
        let old = |manager: &SessionManager| {
            if manager.entries_after(0).is_none() {
                build_context_entries(&manager.entries(), manager.leaf_id())
            } else {
                manager.current_context_entries()
            }
        };
        let big = "x".repeat(64 * 1024);
        let dir = tempfile::tempdir().expect("session directory");
        let directory = dir.path().to_string_lossy();
        let mut manager = SessionManager::create(&directory, Some(&directory), None);
        assert_eq!(replay(&manager), old(&manager));

        manager.append_message(json!({ "role": "user", "content": big, "timestamp": 0 }));
        manager.append_custom("note", Some(json!({ "text": big })));
        let kept = manager.append_message(json!({
            "role": "assistant",
            "content": [{ "type": "text", "text": big }],
            "timestamp": 1,
        }));
        assert!(manager.entries_after(0).is_some());
        assert_eq!(replay(&manager), old(&manager));
        assert_eq!(replay(&manager).len(), 3);

        let kept_id = kept["id"].as_str().expect("kept");
        manager.append_compaction(&big, kept_id, 10, None, Some(json!({ "input": 1 })), None);
        manager.append_message(json!({ "role": "user", "content": "after", "timestamp": 2 }));
        assert!(manager.entries_after(0).is_none());
        assert_eq!(replay(&manager), old(&manager));

        assert!(
            manager
                .create_branched_session(kept_id)
                .expect("fork")
                .is_some()
        );
        assert_eq!(replay(&manager), old(&manager));
        assert!(!replay(&manager).is_empty());
    }

    #[test]
    fn latest_branch_entry_id_by_type_matches_materialized_branch_lookup() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        assert_eq!(
            manager.latest_branch_entry_id_by_type("compaction", None),
            None
        );
        let user =
            manager.append_message(json!({ "role": "user", "content": "hi", "timestamp": 1 }));
        let assistant =
            manager.append_message(json!({ "role": "assistant", "content": [], "timestamp": 2 }));
        let compaction = manager.append_compaction(
            "summary",
            user["id"].as_str().expect("id"),
            10,
            None,
            None,
            None,
        );
        manager.append_message(json!({ "role": "user", "content": "again", "timestamp": 3 }));
        let expected = |kind: &str, role: Option<&str>| {
            manager
                .current_branch()
                .into_iter()
                .rev()
                .find(|entry| {
                    entry["type"] == kind
                        && role.is_none_or(|role| entry["message"]["role"] == role)
                })
                .and_then(|entry| entry["id"].as_str().map(str::to_owned))
        };
        assert_eq!(
            manager.latest_branch_entry_id_by_type("compaction", None),
            compaction["id"].as_str().map(str::to_owned)
        );
        assert_eq!(
            manager.latest_branch_entry_id_by_type("message", Some("assistant")),
            assistant["id"].as_str().map(str::to_owned)
        );
        for (kind, role) in [
            ("compaction", None),
            ("message", Some("assistant")),
            ("message", Some("user")),
            ("label", None),
        ] {
            assert_eq!(
                manager.latest_branch_entry_id_by_type(kind, role),
                expected(kind, role)
            );
        }
    }

    #[test]
    fn latest_current_branch_entry_of_type_matches_the_branch_lookup() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        let check = |manager: &SessionManager| {
            for kind in ["compaction", "message", "label"] {
                let expected = manager
                    .current_branch()
                    .into_iter()
                    .rev()
                    .find(|entry| entry["type"] == kind);
                assert_eq!(
                    manager.latest_current_branch_entry_of_type(kind),
                    expected,
                    "kind {kind}"
                );
            }
        };
        check(&manager);
        let user = manager.append_message(
            json!({ "role": "user", "content": "x".repeat(64 * 1024), "timestamp": 1 }),
        );
        let user_id = user["id"].as_str().expect("id").to_owned();
        manager.append_message(json!({ "role": "assistant", "content": [{ "type": "text", "text": "y".repeat(64 * 1024) }], "stopReason": "stop", "timestamp": 2 }));
        check(&manager);
        let compaction = manager.append_compaction(
            &"s".repeat(64 * 1024),
            &user_id,
            10,
            Some(json!({ "files": ["z".repeat(64 * 1024)] })),
            None,
            None,
        );
        manager.append_message(json!({ "role": "user", "content": "again", "timestamp": 3 }));
        check(&manager);
        // The returned entry's spilled strings are read back from their blobs.
        manager.resident_store.spill_resident();
        check(&manager);
        assert_eq!(
            manager
                .latest_current_branch_entry_of_type("compaction")
                .map(|entry| entry["id"].clone()),
            Some(compaction["id"].clone())
        );
        // A leaf moved back before the compaction no longer sees it.
        manager.set_leaf(Some(&user_id)).expect("leaf");
        check(&manager);
        assert_eq!(
            manager.latest_current_branch_entry_of_type("compaction"),
            None
        );
    }

    #[test]
    fn entry_count_tracks_non_header_entries_and_list_reports_progress() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        assert_eq!(manager.get_entry_count(), 0);
        manager.append_message(json!({ "role": "user", "content": "hi", "timestamp": 1 }));
        manager.append_message(json!({ "role": "assistant", "content": [{"type": "text", "text": "hello"}], "stopReason": "stop", "timestamp": 2 }));
        assert_eq!(manager.get_entry_count(), 2);
        let path = manager.session_file().expect("session file").to_owned();
        assert_eq!(
            SessionManager::open(&path, Some(&dir), None, None)
                .expect("open")
                .get_entry_count(),
            2
        );
        let mut updates = Vec::new();
        let sessions = SessionManager::list(
            &dir,
            Some(&dir),
            Some(&mut |loaded, total, _rows| updates.push((loaded, total))),
        );
        assert_eq!(sessions.len(), 1);
        assert_eq!(updates, vec![(1, 1)]);
        let mut all_updates = Vec::new();
        SessionManager::list_all(
            Some(&dir),
            Some(&mut |loaded, total, _rows| all_updates.push((loaded, total))),
        );
        assert_eq!(all_updates, vec![(1, 1)]);
    }

    #[test]
    fn round_trips_through_the_manager_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(
            &dir,
            Some(&dir),
            Some(NewSessionOptions {
                id: Some("sess-1".to_owned()),
                ..Default::default()
            }),
        );
        manager.append_message(json!({ "role": "user", "content": "hi", "timestamp": 1 }));
        let assistant = manager.append_message(json!({
            "role": "assistant",
            "content": [{"type": "text", "text": "hello"}],
            "usage": { "input": 3, "output": 4, "cacheRead": 5, "cacheWrite": 6, "cost": { "total": 0.5 } },
            "stopReason": "stop",
            "timestamp": 2,
        }));
        let session_file = manager.session_file().expect("session file").to_owned();
        let first_read = std::fs::read_to_string(&session_file).expect("read");
        let reloaded = load_entries_from_file(&session_file);
        let reserialized: String = reloaded
            .iter()
            .map(|entry| format!("{}\n", serialize_entry(entry)))
            .collect();
        assert_eq!(reserialized, first_read);
        assert_eq!(reloaded.len(), 3);
        assert_eq!(reloaded[0]["id"], "sess-1");
        assert_eq!(reloaded[2]["id"], assistant["id"]);
        let totals = manager.usage_totals();
        assert_eq!(
            (
                totals.input,
                totals.output,
                totals.cache_read,
                totals.cache_write
            ),
            (3, 4, 5, 6)
        );
        assert!((totals.cost - 0.5).abs() < f64::EPSILON);
    }

    #[test]
    fn fork_from_copies_source_entries_into_a_new_session_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let source_dir = tmp.path().join("source");
        let target_dir = tmp.path().join("target");
        std::fs::create_dir_all(&source_dir).expect("source dir");
        std::fs::create_dir_all(&target_dir).expect("target dir");
        let source_file = source_dir.join("source-session.jsonl");
        std::fs::write(
            &source_file,
            format!(
                "{}\n{}\n",
                serialize_entry(&header("source", Some(3), dir.as_str())),
                serialize_entry(
                    &json!({ "type": "message", "id": "entry-1", "message": { "role": "user" } })
                )
            ),
        )
        .expect("write source");
        let mut forked = SessionManager::fork_from(
            source_file.to_str().expect("source path"),
            target_dir.to_str().expect("target path"),
            Some(target_dir.to_str().expect("target dir")),
            Some(NewSessionOptions {
                id: Some("forked-session".to_owned()),
                ..Default::default()
            }),
        )
        .expect("fork");
        let forked_file = forked.session_file().expect("forked session file");
        let entries = load_entries_from_file(forked_file);
        assert_eq!(
            entries
                .first()
                .and_then(|entry| entry.get("parentSession"))
                .and_then(Value::as_str),
            Some(source_file.to_str().expect("source path"))
        );
        assert!(
            entries
                .iter()
                .any(|entry| entry.get("id").and_then(Value::as_str) == Some("entry-1"))
        );
        assert_eq!(
            entries
                .first()
                .and_then(|entry| entry.get("cwd"))
                .and_then(Value::as_str),
            Some(target_dir.to_str().expect("target path"))
        );
        forked.dispose();
    }

    #[test]
    fn fork_from_forks_a_headerless_source_and_names_what_it_refuses() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let target_dir = tmp.path().join("target");
        std::fs::create_dir_all(&target_dir).expect("target dir");
        let target = target_dir.to_string_lossy().into_owned();
        let headerless = tmp.path().join("headerless.jsonl");
        std::fs::write(
            &headerless,
            "{\"type\":\"message\",\"id\":\"a\",\"parentId\":null,\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n",
        )
        .expect("write");
        let mut forked =
            SessionManager::fork_from(&headerless.to_string_lossy(), &target, Some(&target), None)
                .expect("headerless fork");
        let entries = load_entries_from_file(forked.session_file().expect("file"));
        assert_eq!(entry_type(&entries[0]), "session");
        assert!(entries.iter().any(|entry| entry["id"] == "a"));
        forked.dispose();

        let empty = tmp.path().join("empty.jsonl");
        std::fs::write(&empty, "\n").expect("write");
        let error =
            SessionManager::fork_from(&empty.to_string_lossy(), &target, Some(&target), None)
                .expect_err("empty refused");
        assert!(error.contains("source session file is empty or has no readable entries"));
        let other = tmp.path().join("package.json");
        std::fs::write(&other, "{\"name\":\"x\"}\n").expect("write");
        let error =
            SessionManager::fork_from(&other.to_string_lossy(), &target, Some(&target), None)
                .expect_err("not a session refused");
        assert!(error.contains("source file is not a session file"));
    }

    #[test]
    fn opening_a_session_with_a_torn_tail_backs_it_up_and_reports_it_once() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("s.jsonl");
        let header = serialize_entry(
            &json!({ "type": "session", "version": CURRENT_SESSION_VERSION, "id": "s", "timestamp": "2026-01-01T00:00:00.000Z", "cwd": "/tmp" }),
        );
        std::fs::write(&path, format!("{header}\n{{\"type\":\"mess")).expect("torn");
        let mut manager =
            SessionManager::open(&path.to_string_lossy(), None, None, None).expect("open");
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            format!("{header}\n")
        );
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        manager.on_recovery(RecoveryListener(Arc::new(
            move |recovery: &crate::session_write_recovery::SessionRecovery| {
                sink.lock().expect("seen").push(recovery.clone());
            },
        )));
        let seen = seen.lock().expect("seen").clone();
        assert_eq!(seen.len(), 1);
        assert_eq!(
            seen[0].cause,
            crate::session_write_recovery::SessionRecoveryCause::Unknown
        );
        assert_eq!(
            std::fs::read_to_string(&seen[0].backup_path).expect("backup"),
            "{\"type\":\"mess"
        );
        manager.append_message(json!({ "role": "user", "content": "a", "timestamp": 1 }));
        manager.append_message(json!({ "role": "assistant", "content": [], "timestamp": 2 }));
        assert_eq!(load_entries_from_file(&path.to_string_lossy()).len(), 3);
    }

    #[test]
    fn a_failed_append_marks_the_tail_and_the_next_append_sets_the_fragment_aside() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut manager = SessionManager::create(
            &tmp.path().to_string_lossy(),
            Some(&tmp.path().to_string_lossy()),
            None,
        );
        let path = PathBuf::from(manager.session_file().expect("file"));
        manager.append_message(json!({ "role": "user", "content": "a", "timestamp": 1 }));
        manager.append_message(json!({ "role": "assistant", "content": [], "timestamp": 2 }));
        // A write the disk cut short, as a failed flushed append leaves it.
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("open");
        file.write_all(b"{\"type\":\"mess").expect("fragment");
        manager.tail_may_be_torn = true;
        manager.torn_tail_cause = crate::session_write_recovery::SessionRecoveryCause::DiskFull;
        manager.append_message(json!({ "role": "user", "content": "b", "timestamp": 3 }));
        assert_eq!(load_entries_from_file(&path.to_string_lossy()).len(), 4);
        assert_eq!(manager.pending_recoveries.len(), 1);
        assert!(
            manager.pending_recoveries[0]
                .notice
                .contains("the disk was full")
        );
    }

    /// A flushed session (a user and an assistant message) in `<tmp>/sessions/project`, so the directory can go
    /// without taking the temp root with it.
    fn flushed_session_in(tmp: &Path) -> (SessionManager, PathBuf, PathBuf) {
        let sessions = tmp.join("sessions").join("project");
        let mut manager = SessionManager::create(
            &tmp.to_string_lossy(),
            Some(&sessions.to_string_lossy()),
            None,
        );
        let path = PathBuf::from(manager.session_file().expect("file"));
        manager.append_message(json!({ "role": "user", "content": "a", "timestamp": 1 }));
        manager.append_message(json!({ "role": "assistant", "content": [], "timestamp": 2 }));
        assert!(manager.is_flushed());
        (manager, sessions, path)
    }

    /// Appends to a session whose file is gone and checks it came back as the whole session: the header first, every
    /// message in order, each parented on the one before, and a single notice for the disappearance.
    fn assert_vanished_file_rewritten_whole(manager: &mut SessionManager, path: &Path) {
        manager.append_message(json!({ "role": "user", "content": "b", "timestamp": 3 }));
        assert_eq!(manager.last_persistence_error(), None);
        let rows: Vec<Value> = std::fs::read_to_string(path)
            .expect("rewritten session file")
            .lines()
            .map(|line| serde_json::from_str(line).expect("JSONL row"))
            .collect();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0]["type"], "session");
        assert_eq!(rows[0]["id"], manager.session_id());
        let contents: Vec<&Value> = rows[1..]
            .iter()
            .map(|row| &row["message"]["content"])
            .collect();
        assert_eq!(contents, [&json!("a"), &json!([]), &json!("b")]);
        assert_eq!(rows[1]["parentId"], Value::Null);
        assert_eq!(rows[2]["parentId"], rows[1]["id"]);
        assert_eq!(rows[3]["parentId"], rows[2]["id"]);
        assert_eq!(manager.pending_recoveries.len(), 1);
        assert_eq!(
            manager.pending_recoveries[0].cause,
            crate::session_write_recovery::SessionRecoveryCause::FileMissing
        );
        assert!(
            manager.pending_recoveries[0]
                .notice
                .contains("rewrote it from memory")
        );
        manager.append_message(json!({ "role": "user", "content": "c", "timestamp": 4 }));
        assert_eq!(load_entries_from_file(&path.to_string_lossy()).len(), 5);
        assert_eq!(manager.pending_recoveries.len(), 1);
    }

    #[test]
    fn a_session_file_deleted_with_its_directory_is_rewritten_whole_from_memory() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (mut manager, sessions, path) = flushed_session_in(tmp.path());
        std::fs::remove_dir_all(&sessions).expect("delete the session directory");
        assert_vanished_file_rewritten_whole(&mut manager, &path);
    }

    #[test]
    fn a_session_file_deleted_alone_is_rewritten_whole_from_memory() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (mut manager, _sessions, path) = flushed_session_in(tmp.path());
        std::fs::remove_file(&path).expect("delete the session file");
        assert_vanished_file_rewritten_whole(&mut manager, &path);
    }

    /// Reads a session file as JSONL rows.
    fn session_rows(path: &Path) -> Vec<Value> {
        std::fs::read_to_string(path)
            .expect("rewritten session file")
            .lines()
            .map(|line| serde_json::from_str(line).expect("JSONL row"))
            .collect()
    }

    #[test]
    fn a_vanished_file_is_rewritten_from_a_trimmed_mirror_naming_the_lost_history() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (mut manager, sessions, path) = flushed_session_in(tmp.path());
        let kept =
            manager.append_message(json!({ "role": "user", "content": "kept", "timestamp": 3 }));
        let compaction = manager.append_compaction(
            "digest",
            kept["id"].as_str().expect("kept id"),
            10,
            None,
            None,
            None,
        );
        assert!(manager.mirror_trimmed);
        std::fs::remove_dir_all(&sessions).expect("delete the session directory");
        manager.append_message(json!({ "role": "user", "content": "after", "timestamp": 4 }));
        assert_eq!(manager.last_persistence_error(), None);
        // A valid session of its own: the header, the kept entry as the root, the compaction, then what followed.
        let rows = session_rows(&path);
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0]["type"], "session");
        assert_eq!(rows[0]["id"], manager.session_id());
        assert_eq!(rows[1]["id"], kept["id"]);
        assert_eq!(rows[1]["parentId"], Value::Null);
        assert_eq!(rows[2]["id"], compaction["id"]);
        assert_eq!(rows[2]["parentId"], kept["id"]);
        assert_eq!(rows[3]["message"]["content"], "after");
        assert_eq!(rows[3]["parentId"], compaction["id"]);
        assert!(
            !manager.mirror_trimmed,
            "the file now holds exactly the mirror"
        );
        assert_eq!(manager.pending_recoveries.len(), 1);
        assert!(
            manager.pending_recoveries[0]
                .notice
                .contains("no longer holds the history before the last compaction")
        );
        manager.append_message(json!({ "role": "user", "content": "again", "timestamp": 5 }));
        assert_eq!(manager.last_persistence_error(), None);
        assert_eq!(load_entries_from_file(&path.to_string_lossy()).len(), 5);
        assert_eq!(manager.pending_recoveries.len(), 1);
    }

    #[test]
    fn a_vanished_file_is_rewritten_with_lost_spilled_strings_as_a_placeholder() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sessions = tmp.path().join("sessions").join("project");
        let mut manager = SessionManager::create(
            &tmp.path().to_string_lossy(),
            Some(&sessions.to_string_lossy()),
            None,
        );
        let path = PathBuf::from(manager.session_file().expect("file"));
        manager
            .append_message(json!({ "role": "user", "content": "x".repeat(2048), "timestamp": 1 }));
        manager.append_message(json!({ "role": "assistant", "content": [], "timestamp": 2 }));
        // Idle parking moves the long string out to `resident-blobs` beside the session file.
        assert!(manager.park_idle_memory());
        std::fs::remove_dir_all(&sessions).expect("delete the session directory");
        manager.append_message(json!({ "role": "user", "content": "b", "timestamp": 3 }));
        assert_eq!(manager.last_persistence_error(), None);
        let rows = session_rows(&path);
        assert_eq!(rows.len(), 4);
        assert!(
            rows.iter()
                .all(|row| !crate::session_resident_store::contains_resident_token(row)),
            "no resident token is written as text"
        );
        assert_eq!(rows[1]["message"]["content"], LOST_RESIDENT_TEXT);
        assert_eq!(rows[3]["message"]["content"], "b");
        assert_eq!(manager.pending_recoveries.len(), 1);
        assert!(
            manager.pending_recoveries[0]
                .notice
                .contains("1 large message content kept only in the deleted session directory")
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_vanished_file_that_cannot_be_written_back_is_reported_once() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (mut manager, sessions, path) = flushed_session_in(tmp.path());
        std::fs::remove_dir_all(&sessions).expect("delete the session directory");
        // A dangling link where the session directory was: the file reads as missing and the directory cannot be
        // recreated.
        std::os::unix::fs::symlink(tmp.path().join("missing").join("dir"), &sessions)
            .expect("block the session directory");
        manager.append_message(json!({ "role": "user", "content": "b", "timestamp": 3 }));
        assert!(manager.last_persistence_error().is_some());
        manager.append_message(json!({ "role": "user", "content": "c", "timestamp": 4 }));
        assert!(manager.last_persistence_error().is_some());
        assert!(!path.exists());
        assert_eq!(manager.pending_recoveries.len(), 1);
        assert!(
            manager.pending_recoveries[0]
                .notice
                .contains("could not be saved")
        );
    }

    #[test]
    fn appending_to_a_missing_session_file_fails_instead_of_creating_a_fragment() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("gone.jsonl");
        let error = append_line(&path.to_string_lossy(), &json!({ "type": "message" }))
            .expect_err("nothing to append to");
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        assert!(!path.exists());
    }

    #[test]
    fn message_id_append_persists_paired_call_keys_without_exposing_them_in_memory() {
        use crate::session_recovery_identity::RecoveryCarrier;

        let dir = tempfile::tempdir().expect("session directory");
        let cwd = dir.path().to_str().expect("fixture path");
        let mut manager = SessionManager::create(cwd, Some(cwd), None);
        let owner = RecoveryCarrier {
            message_id: "owner".into(),
            epoch: "epoch".into(),
            durable_entry_id: None,
        };
        let assistant_id = manager
            .append_owned_message_id(
                json!({"role":"assistant","content":[{"type":"toolCall","id":"call"}]}),
                None,
                Some(&owner),
            )
            .expect("assistant entry id");
        let result_id = manager
            .append_owned_message_id(
                json!({"role":"toolResult","toolCallId":"call","content":[]}),
                None,
                None,
            )
            .expect("tool result entry id");

        let disk = std::fs::read_to_string(manager.session_file().expect("session file"))
            .expect("persisted session");
        let rows: HashMap<String, Value> = disk
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("JSONL row"))
            .filter_map(|row| Some((row.get("id")?.as_str()?.to_owned(), row)))
            .collect();
        assert_eq!(
            rows[&assistant_id]["message"]["content"][0]["runtimeItemKey"],
            "blk:owner:0"
        );
        assert_eq!(rows[&result_id]["runtimeItemKey"], "blk:owner:0");
        assert!(
            manager.entry(&assistant_id).expect("assistant")["message"]["content"][0]
                .get("runtimeItemKey")
                .is_none()
        );
        assert!(
            manager
                .entry(&result_id)
                .expect("tool result")
                .get("runtimeItemKey")
                .is_none()
        );
    }

    #[test]
    fn message_id_identifies_the_written_bytes_with_or_without_a_journal() {
        use crate::session_transcript_journal::TranscriptTransition;
        for journaled in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let cwd = dir.path().to_str().unwrap();
            let mut manager = SessionManager::create(cwd, Some(cwd), None);
            let seed = manager.append_message(json!({"role":"assistant","content":[]}));
            if journaled {
                assert!(!manager.begin_transcript_journal().is_empty());
            }
            let carrier = crate::session_recovery_identity::RecoveryCarrier {
                message_id: "message-owner".into(),
                epoch: "owner-epoch".into(),
                durable_entry_id: None,
            };
            let body = json!({"role":"user","content":"appended","timestamp":9});
            let id = manager
                .append_owned_message_id(
                    body.clone(),
                    Some(maho_ext_api::InputSource::Rpc),
                    Some(&carrier),
                )
                .unwrap();
            let disk = std::fs::read_to_string(manager.session_file().unwrap()).unwrap();
            let line = disk.lines().next_back().unwrap();
            let entry: Value = serde_json::from_str(line).unwrap();
            assert_eq!(entry["id"], id);
            assert_eq!(entry["parentId"], seed["id"]);
            assert_ne!(entry["id"], entry["parentId"]);
            assert_eq!(entry["inputSource"], "rpc");
            assert_eq!(entry["message"], body);
            let transitions = manager.drain_transcript();
            eprintln!(
                "RP2_OWNER {}",
                serde_json::json!({"tag": "append", "argv": maho_support::args_lossy().collect::<Vec<_>>(), "exe": std::env::current_exe().expect("current test executable"), "data": {"disk":line,"id":id,"parent":seed["id"],"journaled":journaled,"transitions":transitions}})
            );
            if journaled {
                let [
                    TranscriptTransition::Append {
                        id: journal_id,
                        entry: Some(bytes),
                        owning_message_id,
                        recovery_epoch,
                        ..
                    },
                ] = transitions.as_slice()
                else {
                    panic!("expected one journaled append");
                };
                assert_eq!(journal_id, &id);
                assert_eq!(bytes, line);
                assert_eq!(owning_message_id.as_ref(), Some(&carrier.message_id));
                assert_eq!(recovery_epoch.as_ref(), Some(&carrier.epoch));
            } else {
                assert!(transitions.is_empty());
            }
        }
    }

    #[test]
    fn the_transcript_journal_records_appends_leaves_and_replacements() {
        use crate::session_transcript_journal::TranscriptTransition;
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        let snapshot = manager.begin_transcript_journal();
        assert!(matches!(
            snapshot.first(),
            Some(TranscriptTransition::Replace { base: None })
        ));
        assert!(matches!(
            snapshot.last(),
            Some(TranscriptTransition::Leaf { leaf_id: None })
        ));
        let carrier = crate::session_recovery_identity::RecoveryCarrier {
            message_id: "m1".into(),
            epoch: "e1".into(),
            durable_entry_id: None,
        };
        let entry = manager.append_owned_message_with_recovery(
            json!({ "role": "user", "content": "hi" }),
            None,
            Some(&carrier),
        );
        assert!(
            entry.get("owningMessageId").is_none(),
            "record bytes are unchanged"
        );
        manager.reset_leaf();
        let drained = manager.drain_transcript();
        assert_eq!(drained.len(), 2);
        let TranscriptTransition::Append {
            id,
            entry: Some(bytes),
            owning_message_id,
            recovery_epoch,
            ..
        } = &drained[0]
        else {
            panic!("append");
        };
        assert_eq!(Some(id.as_str()), entry["id"].as_str());
        assert_eq!(bytes, &serialize_entry(&entry));
        assert_eq!(owning_message_id.as_deref(), Some("m1"));
        assert_eq!(recovery_epoch.as_deref(), Some("e1"));
        assert_eq!(drained[1], TranscriptTransition::Leaf { leaf_id: None });
        assert!(manager.drain_transcript().is_empty());
        manager.new_session(None);
        assert!(matches!(
            manager.drain_transcript().first(),
            Some(TranscriptTransition::Replace { .. })
        ));
    }

    #[test]
    fn fork_from_writes_boundary_and_fork_provenance_returns_it_after_reopen() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let source_dir = tmp.path().join("source");
        let target_dir = tmp.path().join("target");
        std::fs::create_dir_all(&source_dir).expect("source dir");
        std::fs::create_dir_all(&target_dir).expect("target dir");
        let source_file = source_dir.join("source-session.jsonl");
        std::fs::write(
            &source_file,
            format!(
                "{}\n{}\n{}\n",
                serialize_entry(&header("source", Some(3), dir.as_str())),
                serialize_entry(&json!({ "type": "message", "id": "entry-1", "message": { "role": "user" } })),
                serialize_entry(&json!({ "type": "message", "id": "entry-2", "message": { "role": "assistant" } })),
            ),
        )
        .expect("write source");

        let mut forked = SessionManager::fork_from(
            source_file.to_str().expect("source path"),
            target_dir.to_str().expect("target path"),
            Some(target_dir.to_str().expect("target dir")),
            Some(NewSessionOptions {
                id: Some("forked-session".to_owned()),
                ..Default::default()
            }),
        )
        .expect("fork");
        let forked_file = forked
            .session_file()
            .expect("forked session file")
            .to_owned();

        // Check header directly
        let entries = load_entries_from_file(&forked_file);
        assert_eq!(
            entries
                .first()
                .and_then(|entry| entry.get("forkedFromLeafId"))
                .and_then(Value::as_str),
            Some("entry-2")
        );

        // Check fork_provenance on live manager
        let prov = forked.fork_provenance().expect("fork provenance");
        assert_eq!(
            prov.parent_session,
            source_file.to_str().expect("source path")
        );
        assert_eq!(prov.inherited_through_entry_id.as_deref(), Some("entry-2"));
        forked.dispose();

        // Reopen and check fork_provenance again
        let mut reopened = SessionManager::open(
            &forked_file,
            Some(target_dir.to_str().expect("target dir")),
            Some(target_dir.to_str().expect("target path")),
            None,
        )
        .expect("reopen");
        let prov_reopened = reopened
            .fork_provenance()
            .expect("reopened fork provenance");
        assert_eq!(
            prov_reopened.parent_session,
            source_file.to_str().expect("source path")
        );
        assert_eq!(
            prov_reopened.inherited_through_entry_id.as_deref(),
            Some("entry-2")
        );
        reopened.dispose();

        // Old fork without forkedFromLeafId:
        let old_fork_file = target_dir.join("old-fork.jsonl");
        std::fs::write(
            &old_fork_file,
            format!(
                "{}\n{}\n",
                serialize_entry(&json!({
                    "type": "session",
                    "version": 3,
                    "id": "old-fork",
                    "timestamp": "2026-09-24T01:49:15.521Z",
                    "cwd": target_dir.to_str().expect("target path"),
                    "parentSession": source_file.to_str().expect("source path"),
                })),
                serialize_entry(
                    &json!({ "type": "message", "id": "entry-1", "message": { "role": "user" } })
                ),
            ),
        )
        .expect("write old fork");
        let mut old_mgr = SessionManager::open(
            old_fork_file.to_str().expect("old fork file"),
            Some(target_dir.to_str().expect("target dir")),
            Some(target_dir.to_str().expect("target path")),
            None,
        )
        .expect("open old");
        let old_prov = old_mgr.fork_provenance().expect("old fork provenance");
        assert_eq!(
            old_prov.inherited_through_entry_id.as_deref(),
            Some("entry-1")
        );
        old_mgr.dispose();

        // Old fork with unreadable parent:
        let broken_parent_fork_file = target_dir.join("broken-parent-fork.jsonl");
        std::fs::write(
            &broken_parent_fork_file,
            format!(
                "{}\n{}\n",
                serialize_entry(&json!({
                    "type": "session",
                    "version": 3,
                    "id": "broken-fork",
                    "timestamp": "2026-09-24T01:49:15.521Z",
                    "cwd": target_dir.to_str().expect("target path"),
                    "parentSession": "/nonexistent/parent/session.jsonl",
                })),
                serialize_entry(
                    &json!({ "type": "message", "id": "entry-1", "message": { "role": "user" } })
                ),
            ),
        )
        .expect("write broken fork");
        let mut broken_mgr = SessionManager::open(
            broken_parent_fork_file.to_str().expect("broken fork file"),
            Some(target_dir.to_str().expect("target dir")),
            Some(target_dir.to_str().expect("target path")),
            None,
        )
        .expect("open broken");
        assert!(broken_mgr.fork_provenance().is_none());
        broken_mgr.dispose();
    }

    #[test]
    fn dispose_keeps_blobs_while_another_writer_is_live_and_last_writer_cleans_them() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let options = Some(NewSessionOptions {
            id: Some("shared-session".to_owned()),
            ..Default::default()
        });
        let mut first = SessionManager::create(&dir, Some(&dir), options.clone());
        first.append_message(json!({"role":"assistant","content":[]}));
        let session_file = first.session_file().expect("session file").to_owned();
        let mut second =
            SessionManager::open(&session_file, Some(&dir), Some(&dir), None).expect("open");
        let blobs = Path::new(&dir)
            .join("resident-blobs")
            .join("shared-session");
        std::fs::create_dir_all(&blobs).expect("blob directory");
        std::fs::write(blobs.join("blob"), b"resident").expect("blob");
        first.dispose();
        assert!(blobs.join("blob").exists());
        second.dispose();
        assert!(!blobs.exists());
    }

    #[test]
    fn buffers_entries_until_the_first_assistant_message() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        manager.append_message(json!({ "role": "user", "content": "hi", "timestamp": 1 }));
        let session_file = manager.session_file().expect("session file").to_owned();
        assert!(!Path::new(&session_file).exists());
        manager.append_message(
            json!({ "role": "assistant", "content": [], "stopReason": "stop", "timestamp": 2 }),
        );
        let content = std::fs::read_to_string(&session_file).expect("read");
        assert_eq!(content.lines().count(), 3);
        assert!(manager.is_flushed());
    }

    #[test]
    fn migrates_v1_to_v2_with_tree_ids_and_first_kept_entry_id() {
        let mut entries = vec![
            header("sess", None, "/w"),
            json!({ "type": "message", "timestamp": "2026-09-24T01:00:00.000Z", "message": { "role": "user", "content": "a" } }),
            json!({ "type": "message", "timestamp": "2026-09-24T01:00:01.000Z", "message": { "role": "assistant", "content": [] } }),
            json!({ "type": "compaction", "timestamp": "2026-09-24T01:00:02.000Z", "summary": "s", "firstKeptEntryIndex": 2, "tokensBefore": 10 }),
        ];
        assert!(migrate_to_current_version(&mut entries));
        assert_eq!(entries[0]["version"], 3);
        assert!(entries[1]["id"].is_string());
        assert_eq!(entries[1]["parentId"], Value::Null);
        assert_eq!(entries[2]["parentId"], entries[1]["id"]);
        assert_eq!(entries[3]["parentId"], entries[2]["id"]);
        assert_eq!(entries[3]["firstKeptEntryId"], entries[2]["id"]);
        assert!(entries[3].get("firstKeptEntryIndex").is_none());
        assert_eq!(entries[3]["version"], Value::Null);
    }

    #[test]
    fn migrates_v2_to_v3_and_renames_hook_message() {
        let mut entries = vec![
            header("sess", Some(2), "/w"),
            json!({ "type": "message", "id": "a", "parentId": null, "timestamp": "t", "message": { "role": "hookMessage", "content": "x" } }),
        ];
        assert!(migrate_to_current_version(&mut entries));
        assert_eq!(entries[0]["version"], 3);
        assert_eq!(entries[1]["message"]["role"], "custom");
    }

    #[test]
    fn a_v3_file_is_not_migrated_again() {
        let mut entries = vec![header("sess", Some(3), "/w")];
        assert!(!migrate_to_current_version(&mut entries));
        assert_eq!(entries[0]["version"], 3);
    }

    #[test]
    fn opening_a_v2_file_rewrites_it_at_version_3() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("2026-09-24T01-00-00-000Z_sess.jsonl");
        let lines = [
            r#"{"type":"session","version":2,"id":"sess","timestamp":"2026-09-24T01:00:00.000Z","cwd":"/w"}"#,
            r#"{"type":"message","id":"a","parentId":null,"timestamp":"2026-09-24T01:00:01.000Z","message":{"role":"hookMessage","content":"x"}}"#,
        ];
        std::fs::write(&path, format!("{}\n", lines.join("\n"))).expect("write");
        let manager = SessionManager::open(
            &path.to_string_lossy(),
            Some(&tmp.path().to_string_lossy()),
            None,
            None,
        )
        .expect("open");
        assert_eq!(manager.header().expect("header")["version"], 3);
        let rewritten = std::fs::read_to_string(&path).expect("read");
        assert!(rewritten.contains("\"version\":3"));
        assert!(rewritten.contains("\"role\":\"custom\""));
        assert_eq!(manager.session_id(), "sess");
        let expected_cwd = if cfg!(windows) { "W:\\" } else { "/w" };
        assert_eq!(manager.cwd(), expected_cwd);
    }

    #[test]
    fn build_session_context_follows_the_leaf_path_and_the_latest_compaction() {
        let entries = vec![
            json!({ "type": "message", "id": "a", "parentId": null, "timestamp": "t1", "message": { "role": "user", "content": "one" } }),
            json!({ "type": "message", "id": "b", "parentId": "a", "timestamp": "t2", "message": { "role": "assistant", "content": [], "provider": "anthropic", "model": "claude", "stopReason": "stop" } }),
            json!({ "type": "message", "id": "c", "parentId": "b", "timestamp": "t3", "message": { "role": "user", "content": "two" } }),
            json!({ "type": "compaction", "id": "d", "parentId": "c", "timestamp": "t4", "summary": "sum", "firstKeptEntryId": "c", "tokensBefore": 7 }),
            json!({ "type": "message", "id": "e", "parentId": "d", "timestamp": "t5", "message": { "role": "user", "content": "three" } }),
        ];
        let context = build_session_context(&entries, None);
        assert_eq!(context.messages.len(), 3);
        assert_eq!(context.messages[0]["role"], "compactionSummary");
        assert_eq!(context.messages[0]["summary"], "sum");
        assert_eq!(context.messages[1]["content"], "two");
        assert_eq!(context.messages[2]["content"], "three");
        assert_eq!(
            context.model,
            Some(("anthropic".to_owned(), "claude".to_owned()))
        );
        let branch = build_context_entries(&entries, Some("b"));
        assert_eq!(branch.len(), 2);
        assert_eq!(branch[0]["id"], "a");
        assert!(build_context_entries(&entries, Some("")).is_empty());
    }

    #[test]
    fn compaction_keeps_the_first_user_message_verbatim_across_chained_compactions() {
        let brief = "원래 요청: 이 버그를 고쳐줘";
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        let root =
            manager.append_message(json!({ "role": "user", "content": brief, "timestamp": 1 }));
        manager.append_message(
            json!({ "role": "assistant", "content": [], "provider": "p", "model": "m" }),
        );
        let kept =
            manager.append_message(json!({ "role": "user", "content": "second", "timestamp": 2 }));
        let first = manager.append_compaction(
            "digest",
            kept["id"].as_str().expect("kept"),
            10,
            None,
            None,
            None,
        );
        assert_eq!(first["firstUserMessage"]["entryId"], root["id"]);
        assert_eq!(first["firstUserMessage"]["message"]["content"], brief);
        manager.append_message(
            json!({ "role": "assistant", "content": [], "provider": "p", "model": "m" }),
        );
        let later =
            manager.append_message(json!({ "role": "user", "content": "third", "timestamp": 3 }));
        let second = manager.append_compaction(
            "digest 2",
            later["id"].as_str().expect("later"),
            10,
            None,
            None,
            None,
        );
        assert_eq!(second["firstUserMessage"], first["firstUserMessage"]);
        let context = manager.current_context();
        let user_texts: Vec<&Value> = context
            .messages
            .iter()
            .filter(|message| message["role"] == "user")
            .map(|message| &message["content"])
            .collect();
        assert_eq!(user_texts, vec![&json!(brief), &json!("third")]);
        assert_eq!(context.messages[1]["role"], "compactionSummary");
        assert_eq!(context.messages[1]["summary"], "digest 2");
        assert_eq!(context.entry_ids[0], second["id"].as_str().expect("id"));

        let mut unpinned = SessionManager::in_memory("/tmp", None, None);
        let only =
            unpinned.append_message(json!({ "role": "user", "content": brief, "timestamp": 1 }));
        let entry = unpinned.append_compaction(
            "digest",
            only["id"].as_str().expect("id"),
            10,
            None,
            None,
            None,
        );
        assert!(entry.get("firstUserMessage").is_none());
    }

    #[test]
    fn a_compaction_records_the_reply_language_and_its_summary_names_it() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        manager.append_message(
            json!({ "role": "user", "content": "이 함수 좀 고쳐줘", "timestamp": 1 }),
        );
        manager.append_message(
            json!({ "role": "assistant", "content": [], "provider": "p", "model": "m" }),
        );
        let kept = manager
            .append_message(json!({ "role": "user", "content": "계속 진행해줘", "timestamp": 2 }));
        let replaced = manager.current_context().messages;
        let entry = manager.append_compaction_with_reply_language(
            "digest",
            kept["id"].as_str().expect("kept"),
            10,
            None,
            None,
            None,
            crate::compaction_reply_language::compaction_reply_language_fields(&replaced),
        );
        assert_eq!(entry["userLanguage"], "Korean");
        assert_eq!(entry["userLanguageRequested"], false);
        let context = manager.current_context();
        let summary = context
            .messages
            .iter()
            .find(|message| message["role"] == "compactionSummary")
            .expect("summary");
        assert_eq!(summary["userLanguage"], "Korean");
        let converted = crate::messages::convert_to_llm(context.messages.clone());
        let summary_text = converted
            .iter()
            .filter_map(|message| message["content"][0]["text"].as_str())
            .find(|text| text.contains("<summary>"))
            .expect("summary text");
        assert!(
            summary_text.contains("Reply language: Korean (the language of the user's messages).")
        );

        // An entry written before the record existed reads the language from the user turns on its path.
        let mut legacy = SessionManager::in_memory("/tmp", None, None);
        legacy.append_message(
            json!({ "role": "user", "content": "이 함수 좀 고쳐줘", "timestamp": 1 }),
        );
        let kept = legacy
            .append_message(json!({ "role": "user", "content": "계속 진행해줘", "timestamp": 2 }));
        let entry = legacy.append_compaction(
            "digest",
            kept["id"].as_str().expect("kept"),
            10,
            None,
            None,
            None,
        );
        assert!(entry.get("userLanguage").is_none());
        let summary = legacy
            .current_context()
            .messages
            .into_iter()
            .find(|message| message["role"] == "compactionSummary")
            .expect("summary");
        assert_eq!(summary["userLanguage"], "Korean");
    }

    #[test]
    fn build_session_context_stamps_each_message_with_its_entry_id() {
        let entries = vec![
            json!({ "type": "message", "id": "a", "parentId": null, "timestamp": "t1", "message": { "role": "user", "content": "one" } }),
            json!({ "type": "model_change", "id": "b", "parentId": "a", "timestamp": "t2", "provider": "anthropic", "modelId": "opus" }),
            json!({ "type": "compaction", "id": "c", "parentId": "b", "timestamp": "t3", "summary": "sum", "firstKeptEntryId": "a", "tokensBefore": 7 }),
            json!({ "type": "message", "id": "d", "parentId": "c", "timestamp": "t4", "message": { "role": "user", "content": "two" } }),
        ];
        let context = build_session_context(&entries, None);
        assert_eq!(
            context.entry_ids,
            vec!["c".to_owned(), "a".to_owned(), "d".to_owned()]
        );
        assert!(
            context
                .messages
                .iter()
                .all(|message| message.get("id").is_none())
        );
    }

    #[test]
    fn omit_unsafe_checkpoint_repairs_only_its_retained_messages() {
        let unsafe_result = json!({ "role": "toolResult", "toolCallId": "t", "toolName": "read", "content": [{ "type": "image", "mimeType": "image/png" }], "isError": false, "timestamp": 2 });
        let call = json!({ "role": "assistant", "content": [{ "type": "toolCall", "id": "t", "name": "read", "arguments": {} }], "timestamp": 1 });
        let build = |policy: Option<&str>| {
            let details = policy.map_or(
                Value::Null,
                |policy| json!({ "retainedMessagePolicy": policy }),
            );
            let entries = vec![
                json!({ "type": "message", "id": "a", "parentId": null, "timestamp": "t1", "message": { "role": "user", "content": "task", "timestamp": 0 } }),
                json!({ "type": "message", "id": "b", "parentId": "a", "timestamp": "t2", "message": call }),
                json!({ "type": "message", "id": "c", "parentId": "b", "timestamp": "t3", "message": unsafe_result }),
                json!({ "type": "compaction", "id": "d", "parentId": "c", "timestamp": "t4", "summary": "s", "firstKeptEntryId": "a", "tokensBefore": 1, "details": details }),
                json!({ "type": "message", "id": "e", "parentId": "d", "timestamp": "t5", "message": { "role": "toolResult", "toolCallId": "later", "toolName": "read", "content": [{ "type": "image", "mimeType": "image/png" }], "isError": false, "timestamp": 9 } }),
            ];
            build_session_context(&entries, None)
        };
        let plain = build(None);
        assert_eq!(plain.messages[3], unsafe_result);
        let repaired = build(Some("omit-unsafe-v1"));
        assert_eq!(repaired.entry_ids, plain.entry_ids);
        // The retained assistant is unsafe (bare envelope), so it and its result are omitted together.
        assert_eq!(repaired.messages[2]["role"], "user");
        assert_eq!(repaired.messages[3]["role"], "user");
        // Messages after the checkpoint keep their normal semantics.
        assert_eq!(repaired.messages[4], plain.messages[4]);
    }

    #[test]
    fn a_fallback_window_restores_the_primary_model_and_thinking_level() {
        let entries = vec![
            json!({ "type": "thinking_level_change", "id": "a", "parentId": null, "timestamp": "t", "thinkingLevel": "high" }),
            json!({ "type": "model_change", "id": "b", "parentId": "a", "timestamp": "t", "provider": "anthropic", "modelId": "opus" }),
            json!({ "type": "model_change", "id": "c", "parentId": "b", "timestamp": "t", "provider": "google", "modelId": "flash", "reason": "fallback", "originalProvider": "anthropic", "originalModelId": "opus" }),
            json!({ "type": "thinking_level_change", "id": "d", "parentId": "c", "timestamp": "t", "thinkingLevel": "low" }),
        ];
        let context = build_session_context(&entries, None);
        assert_eq!(
            context.model,
            Some(("anthropic".to_owned(), "opus".to_owned()))
        );
        assert_eq!(context.thinking_level, "high");
        let mut reverted = entries.clone();
        reverted.push(json!({ "type": "model_change", "id": "e", "parentId": "d", "timestamp": "t", "provider": "anthropic", "modelId": "opus", "reason": "fallback-revert" }));
        assert_eq!(
            build_session_context(&reverted, None).thinking_level,
            "high"
        );
    }

    #[test]
    fn an_assistant_message_from_another_provider_restores_the_model() {
        let entries = vec![
            json!({ "type": "model_change", "id": "a", "parentId": null, "timestamp": "t", "provider": "anthropic", "modelId": "opus" }),
            json!({ "type": "message", "id": "b", "parentId": "a", "timestamp": "t", "message": { "role": "assistant", "content": [], "provider": "google", "model": "flash", "stopReason": "stop" } }),
            json!({ "type": "message", "id": "c", "parentId": "b", "timestamp": "t", "message": { "role": "assistant", "content": [], "provider": "anthropic", "model": "opus-wire", "stopReason": "stop" } }),
        ];
        assert_eq!(
            build_session_context(&entries, None).model,
            Some(("anthropic".to_owned(), "opus-wire".to_owned()))
        );
    }

    #[test]
    fn entries_missing_their_content_project_an_empty_array() {
        let entry = json!({ "type": "message", "id": "a", "parentId": null, "timestamp": "t", "message": { "role": "user", "content": null } });
        let messages = session_entry_to_context_messages(&entry);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["content"], Value::Array(Vec::new()));
        let custom = json!({ "type": "custom", "id": "b", "parentId": null, "timestamp": "t", "customType": "x" });
        assert!(session_entry_to_context_messages(&custom).is_empty());
    }

    #[test]
    fn labels_and_session_names_track_the_latest_entry() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        let first =
            manager.append_message(json!({ "role": "user", "content": "a", "timestamp": 1 }));
        manager
            .append_label(first["id"].as_str().unwrap_or_default(), Some("start"))
            .expect("label");
        assert_eq!(
            manager.label(first["id"].as_str().unwrap_or_default()),
            Some("start")
        );
        manager
            .append_label(first["id"].as_str().unwrap_or_default(), None)
            .expect("label");
        assert_eq!(
            manager.label(first["id"].as_str().unwrap_or_default()),
            None
        );
        manager.append_session_info(Some("  named  "));
        assert_eq!(manager.session_name(), Some("named"));
        manager.append_session_info(Some("   "));
        assert_eq!(manager.session_name(), None);
    }

    #[test]
    fn an_empty_label_clears_like_no_label_and_stays_cleared_after_reload() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        let first =
            manager.append_message(json!({ "role": "user", "content": "a", "timestamp": 1 }));
        manager.append_message(json!({ "role": "assistant", "content": [], "timestamp": 2 }));
        let id = first["id"].as_str().unwrap_or_default().to_owned();
        manager.append_label(&id, Some("start")).expect("label");
        manager.append_label(&id, Some("")).expect("clear");
        assert_eq!(manager.label(&id), None);
        let session_file = manager.session_file().expect("session file").to_owned();
        let reopened = SessionManager::open(&session_file, Some(&dir), None, None).expect("open");
        assert_eq!(reopened.label(&id), None);
    }

    #[test]
    fn open_derives_the_session_dir_from_the_file_and_terminates_the_last_line() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let custom = tmp.path().join("custom");
        std::fs::create_dir_all(&custom).expect("dir");
        let path = custom.join("s.jsonl");
        let header = serialize_entry(
            &json!({ "type": "session", "version": CURRENT_SESSION_VERSION, "id": "s", "timestamp": "2026-01-01T00:00:00.000Z", "cwd": "/tmp" }),
        );
        std::fs::write(&path, &header).expect("unterminated header");
        let mut manager =
            SessionManager::open(&path.to_string_lossy(), None, None, None).expect("open");
        assert_eq!(manager.session_dir(), custom.to_string_lossy());
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            format!("{header}\n")
        );
        manager.append_message(json!({ "role": "user", "content": "a", "timestamp": 1 }));
        manager.append_message(json!({ "role": "assistant", "content": [], "timestamp": 2 }));
        assert_eq!(load_entries_from_file(&path.to_string_lossy()).len(), 3);
    }

    #[test]
    fn session_names_collapse_line_breaks_and_labels_require_an_existing_target() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        let entry = manager.append_session_info(Some(" first\r\n\nsecond "));
        assert_eq!(entry["name"], "first second");
        assert_eq!(manager.session_name(), Some("first second"));
        assert_eq!(
            manager.append_label("missing", Some("x")),
            Err("Entry missing not found".to_owned())
        );
    }

    #[test]
    fn tree_children_follow_parent_ids() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        let root =
            manager.append_message(json!({ "role": "user", "content": "a", "timestamp": 1 }));
        let root_id = root["id"].as_str().unwrap_or_default().to_owned();
        manager.set_leaf(Some(&root_id)).expect("leaf");
        let left =
            manager.append_message(json!({ "role": "assistant", "content": [], "timestamp": 2 }));
        manager.set_leaf(Some(&root_id)).expect("leaf");
        let right =
            manager.append_message(json!({ "role": "assistant", "content": [], "timestamp": 3 }));
        let trees = manager.get_tree();
        assert_eq!(trees.len(), 1);
        let tree = &trees[0];
        assert_eq!(tree.entry["id"], root_id);
        assert_eq!(tree.children.len(), 2);
        assert_eq!(tree.children[0].entry["id"], left["id"]);
        assert_eq!(tree.children[1].entry["id"], right["id"]);
        assert_eq!(
            manager.leaf_id(),
            Some(right["id"].as_str().unwrap_or_default())
        );
    }

    #[test]
    fn branching_rejects_unknown_ids_and_summaries_record_the_abandoned_leaf() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        let root =
            manager.append_message(json!({ "role": "user", "content": "a", "timestamp": 1 }));
        let root_id = root["id"].as_str().unwrap_or_default().to_owned();
        let leaf =
            manager.append_message(json!({ "role": "user", "content": "b", "timestamp": 2 }));
        assert_eq!(
            manager.set_leaf(Some("missing")),
            Err("Entry missing not found".to_owned())
        );
        assert_eq!(manager.leaf_id(), leaf["id"].as_str());
        assert!(
            manager
                .branch_with_summary(Some("missing"), "s", None, None, None)
                .is_err()
        );
        let summary = manager
            .branch_with_summary(Some(&root_id), "s", None, None, None)
            .expect("summary");
        assert_eq!(summary["fromId"], leaf["id"]);
        assert_eq!(summary["parentId"], json!(root_id));
        manager.reset_leaf();
        let at_root = manager
            .branch_with_summary(None, "t", None, None, None)
            .expect("root summary");
        assert_eq!(at_root["fromId"], "root");
        assert_eq!(at_root["parentId"], Value::Null);
    }

    #[test]
    fn branched_sessions_keep_only_the_leaf_path_and_rechain_labels() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        let previous = manager.session_file().unwrap_or_default().to_owned();
        let root =
            manager.append_message(json!({ "role": "user", "content": "a", "timestamp": 1 }));
        let root_id = root["id"].as_str().unwrap_or_default().to_owned();
        let label = manager
            .append_label(&root_id, Some("start"))
            .expect("label");
        let answer =
            manager.append_message(json!({ "role": "assistant", "content": [], "timestamp": 2 }));
        let answer_id = answer["id"].as_str().unwrap_or_default().to_owned();
        manager.set_leaf(Some(&root_id)).expect("leaf");
        let abandoned =
            manager.append_message(json!({ "role": "user", "content": "x", "timestamp": 3 }));
        assert!(manager.create_branched_session("missing").is_err());
        let file = manager
            .create_branched_session(&answer_id)
            .expect("branch")
            .expect("file");
        assert_eq!(
            manager.header().expect("header")["parentSession"],
            json!(previous)
        );
        assert!(
            manager
                .entry(abandoned["id"].as_str().unwrap_or_default())
                .is_none()
        );
        assert!(
            manager
                .entry(label["id"].as_str().unwrap_or_default())
                .is_none()
        );
        assert_eq!(
            manager.entry(&answer_id).expect("answer")["parentId"],
            json!(root_id)
        );
        assert_eq!(manager.label(&root_id), Some("start"));
        assert_eq!(load_entries_from_file(&file).len(), 4);

        let mut memory = SessionManager::in_memory("/tmp", None, None);
        let kept = memory.append_message(json!({ "role": "user", "content": "a", "timestamp": 1 }));
        memory.append_message(json!({ "role": "user", "content": "b", "timestamp": 2 }));
        assert_eq!(
            memory.create_branched_session(kept["id"].as_str().unwrap_or_default()),
            Ok(None)
        );
        assert_eq!(memory.entries().len(), 1);
        assert_eq!(memory.header().expect("header").get("parentSession"), None);
    }

    #[test]
    fn branched_sessions_of_a_trimmed_mirror_match_an_untrimmed_copy() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let copies = tempfile::tempdir().expect("copies");
        let copies_dir = copies.path().to_string_lossy().into_owned();
        let id = |entry: &Value| entry["id"].as_str().expect("id").to_owned();
        let without_header = |entries: Vec<Value>| -> Vec<Value> {
            entries
                .into_iter()
                .filter(|entry| entry_type(entry) != "session")
                .collect()
        };
        // 0: a message the trim drops, 1: `firstKeptEntryId`, 2: an entry after the compaction.
        for case in 0..3 {
            let mut manager = SessionManager::create(&dir, Some(&dir), None);
            let old =
                manager.append_message(json!({ "role": "user", "content": "old", "timestamp": 1 }));
            manager.append_message(
                json!({ "role": "assistant", "content": [], "provider": "p", "model": "m" }),
            );
            let kept = manager
                .append_message(json!({ "role": "user", "content": "kept", "timestamp": 2 }));
            manager.append_compaction("digest", &id(&kept), 10, None, None, None);
            let after = manager
                .append_message(json!({ "role": "user", "content": "after", "timestamp": 3 }));
            assert!(manager.mirror_trimmed, "case {case}: the compaction trims");
            assert!(
                !manager.contains_entry(&id(&old)),
                "case {case}: old is trimmed"
            );
            let leaf = id(&[old, kept, after][case]);

            let copy = copies.path().join(format!("copy-{case}.jsonl"));
            std::fs::copy(manager.session_file().expect("session file"), &copy).expect("copy");
            let mut untrimmed =
                SessionManager::open(&copy.to_string_lossy(), Some(&copies_dir), None, None)
                    .expect("open copy");
            assert!(!untrimmed.mirror_trimmed);

            let file = manager.create_branched_session(&leaf).expect("fork");
            let expected_file = untrimmed.create_branched_session(&leaf).expect("fork copy");
            assert!(
                !manager.mirror_trimmed,
                "case {case}: the fork is untrimmed"
            );
            assert_eq!(manager.trimmed_entry_count, 0);
            assert_eq!(manager.full_entry_count, untrimmed.full_entry_count);
            assert_eq!(manager.verbatim_from_count, untrimmed.verbatim_from_count);
            assert_eq!(manager.is_flushed(), untrimmed.is_flushed());
            // Whole-history readers, before any flush in the case that defers it.
            assert_eq!(manager.entries(), untrimmed.entries(), "case {case}");
            assert_eq!(manager.entries().len(), 2 * case + 1, "case {case}");
            assert_eq!(manager.current_context(), untrimmed.current_context());
            assert_eq!(
                manager.entries_of_types(&["message"]),
                untrimmed.entries_of_types(&["message"])
            );
            if manager.is_flushed() {
                assert_eq!(
                    without_header(load_entries_from_file(&file.expect("file"))),
                    without_header(load_entries_from_file(&expected_file.expect("file"))),
                    "case {case}"
                );
            } else {
                assert_eq!(
                    case, 0,
                    "only the fork before any assistant defers its write"
                );
            }
        }
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        manager.append_message(json!({ "role": "user", "content": "a", "timestamp": 1 }));
        manager.append_message(
            json!({ "role": "assistant", "content": [], "provider": "p", "model": "m" }),
        );
        let kept =
            manager.append_message(json!({ "role": "user", "content": "b", "timestamp": 2 }));
        manager.append_compaction("digest", &id(&kept), 10, None, None, None);
        assert!(manager.mirror_trimmed);
        assert_eq!(
            manager.create_branched_session("missing"),
            Err("Entry missing not found".to_owned())
        );
    }

    #[test]
    fn branch_queries_follow_the_current_leaf() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        let info = manager.append_session_info(Some("n"));
        assert!(!manager.has_context_messages());
        let thinking = manager.append_thinking_level_change("high", None);
        assert!(manager.has_thinking_level_changes());
        let message =
            manager.append_message(json!({ "role": "user", "content": "a", "timestamp": 1 }));
        assert!(manager.has_context_messages());
        manager.append_compaction(
            "s",
            message["id"].as_str().unwrap_or_default(),
            1,
            None,
            None,
            None,
        );
        assert_eq!(manager.count_compactions(), 1);
        assert_eq!(
            manager.children(info["id"].as_str().unwrap_or_default()),
            vec![thinking.clone()]
        );
        assert!(
            manager.entry_order(message["id"].as_str().unwrap_or_default())
                > manager.entry_order(thinking["id"].as_str().unwrap_or_default())
        );
        manager.set_leaf(info["id"].as_str()).expect("leaf");
        assert!(!manager.has_context_messages());
        assert!(!manager.has_thinking_level_changes());
    }

    #[test]
    fn a_reset_leaf_yields_an_empty_current_context() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        manager.append_message(json!({ "role": "user", "content": "a", "timestamp": 1 }));
        manager.append_message(json!({ "role": "user", "content": "b", "timestamp": 2 }));
        assert_eq!(manager.current_context().messages.len(), 2);
        manager.reset_leaf();
        assert!(manager.current_context().messages.is_empty());
        assert!(manager.current_branch().is_empty());
        assert!(manager.current_context_entries().is_empty());
    }

    #[test]
    fn configuration_updates_carry_the_reasoning_effort_into_context() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        let entry = manager.append_configuration_update("high");
        assert_eq!(entry["reasoning"], json!({ "effort": "high" }));
        let context = manager.current_context();
        assert_eq!(
            context.configuration_update,
            Some(json!({ "effort": "high" }))
        );
        assert_eq!(context.messages[0]["role"], "configurationUpdate");
    }

    #[test]
    fn rejected_model_changes_are_recorded_but_stay_out_of_context() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        let mut budget = Map::new();
        budget.insert("contextWindow".to_owned(), Value::from(1000));
        let entry = manager.append_model_change_rejected(
            "p",
            "m",
            "context-budget",
            "too big",
            Some(budget),
        );
        assert_eq!(entry["type"], "model_change_rejected");
        assert_eq!(entry["modelId"], "m");
        assert_eq!(entry["contextWindow"], 1000);
        let context = manager.current_context();
        assert!(context.messages.is_empty());
        assert_eq!(context.model, None);
    }

    #[test]
    fn tree_returns_orphans_as_roots_and_sorts_children_by_timestamp() {
        let entries = vec![
            header("s", Some(3), "/tmp"),
            json!({ "type": "custom", "id": "root", "parentId": null, "timestamp": "2024-01-01T00:00:00.000Z", "customType": "x" }),
            json!({ "type": "custom", "id": "late", "parentId": "root", "timestamp": "2024-01-01T00:00:09.000Z", "customType": "x" }),
            json!({ "type": "custom", "id": "early", "parentId": "root", "timestamp": "2024-01-01T00:00:01.000Z", "customType": "x" }),
            json!({ "type": "custom", "id": "orphan", "parentId": "gone", "timestamp": "2024-01-01T00:00:02.000Z", "customType": "x" }),
        ];
        let manager = SessionManager::in_memory("/tmp", None, Some(entries));
        let trees = manager.get_tree();
        assert_eq!(
            trees
                .iter()
                .map(|node| node.entry["id"].clone())
                .collect::<Vec<_>>(),
            vec![json!("root"), json!("orphan")]
        );
        assert_eq!(
            trees[0]
                .children
                .iter()
                .map(|node| node.entry["id"].clone())
                .collect::<Vec<_>>(),
            vec![json!("early"), json!("late")]
        );
    }

    #[test]
    fn session_ids_are_validated() {
        assert_valid_session_id("abc-123_x.y");
        assert_valid_session_id("a");
        let result = std::panic::catch_unwind(|| assert_valid_session_id("-bad"));
        assert!(result.is_err());
        let result = std::panic::catch_unwind(|| assert_valid_session_id("bad-"));
        assert!(result.is_err());
        let result = std::panic::catch_unwind(|| assert_valid_session_id("bad/id"));
        assert!(result.is_err());
        let result = std::panic::catch_unwind(|| assert_valid_session_id(""));
        assert!(result.is_err());
    }

    #[test]
    fn default_session_dir_encodes_the_cwd() {
        let agent_dir = resolve_path(
            "/home/indo/.omo/agent",
            "/home/indo/.omo/agent",
            &PathInputOptions::default(),
        );
        let expected = Path::new(&agent_dir)
            .join("sessions")
            .join("--home-indo-piratetalk--")
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            get_default_session_dir_path("/home/indo/piratetalk", "/home/indo/.omo/agent"),
            expected
        );
    }

    fn saved_session(cwd: &str, dir: &str) -> String {
        let mut manager = SessionManager::create(cwd, Some(dir), None);
        manager.append_message(json!({ "role": "user", "content": "hi", "timestamp": 1 }));
        manager.append_message(json!({ "role": "assistant", "content": [{"type": "text", "text": "hello"}], "stopReason": "stop", "timestamp": 2 }));
        manager.session_file().expect("session file").to_owned()
    }

    #[test]
    fn two_cwds_that_share_a_folder_name_each_see_only_their_own_sessions() {
        let agent = tempfile::tempdir().expect("tempdir");
        let agent = agent.path().to_string_lossy().into_owned();
        let (dashed, nested) = ("/a/b-c", "/a/b/c");
        let dir = get_default_session_dir_with(dashed, &agent);
        assert_eq!(dir, get_default_session_dir_with(nested, &agent));
        let ours = saved_session(dashed, &dir);
        let recent = |cwd: &str| SessionManager::recent_session_file_with(cwd, None, &agent);
        assert_eq!(recent(nested), None);
        let theirs = saved_session(nested, &dir);
        assert_eq!(recent(dashed), Some(ours.clone()));
        assert_eq!(recent(nested), Some(theirs.clone()));
        for (cwd, path) in [(dashed, ours), (nested, theirs)] {
            let listed = SessionManager::list_with(cwd, None, &agent, None);
            assert_eq!(
                listed.into_iter().map(|row| row.path).collect::<Vec<_>>(),
                [path]
            );
        }
    }

    #[test]
    fn a_session_folder_that_cannot_be_created_is_named_with_the_reason() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("file");
        std::fs::write(&file, "").expect("write");
        let blocked = file.join("sessions").to_string_lossy().into_owned();
        let message = try_create_session_dir(&blocked).expect_err("a file is in the way");
        assert!(message.contains(&format!("{blocked}: ")), "{message}");
    }

    #[test]
    fn the_default_folder_of_a_cwd_is_filtered_as_its_own() {
        let own = get_default_session_dir_path("/a/b-c", &get_agent_dir());
        assert_eq!(
            session_dir_cwd_filter("/a/b-c", &own),
            CwdFilter::own_dir("/a/b-c")
        );
        assert_eq!(
            session_dir_cwd_filter("/a/b-c", "/elsewhere"),
            CwdFilter::shared_dir("/a/b-c")
        );
    }

    #[test]
    fn a_session_with_a_very_long_cwd_is_saved_and_opens_again() {
        let agent = tempfile::tempdir().expect("tempdir");
        let agent = agent.path().to_string_lossy().into_owned();
        let mut dirs = Vec::new();
        for cwd in [
            format!("/work/{}", "x".repeat(300)),
            format!("/work/{}y", "x".repeat(300)),
            // Two bytes per letter, at both offsets, so one cut falls inside a letter.
            format!("/work/{}", "é".repeat(150)),
            format!("/works/{}", "é".repeat(150)),
        ] {
            let dir = get_default_session_dir_with(&cwd, &agent);
            let name = Path::new(&dir).file_name().expect("name").len();
            assert!((190..=MAX_SESSION_DIR_NAME_BYTES).contains(&name), "{name}");
            assert!(Path::new(&dir).is_dir(), "{dir}");
            let saved = saved_session(&cwd, &dir);
            let found = find_most_recent_session(&dir, Some(&CwdFilter::own_dir(&cwd)));
            assert_eq!(found.as_deref(), Some(saved.as_str()));
            let opened = SessionManager::open(&saved, Some(&dir), None, None).expect("open");
            assert_eq!(opened.get_entry_count(), 2);
            dirs.push(dir);
        }
        dirs.sort();
        dirs.dedup();
        assert_eq!(dirs.len(), 4, "each cwd has its own folder");
    }

    #[test]
    fn a_folder_name_is_shortened_only_above_the_limit() {
        let at_limit = format!("/{}", "x".repeat(MAX_SESSION_DIR_NAME_BYTES - 4));
        assert_eq!(
            session_dir_name(&at_limit),
            format!("--{}--", &at_limit[1..])
        );
        let above = session_dir_name(&format!("{at_limit}x"));
        assert_eq!(above.len(), MAX_SESSION_DIR_NAME_BYTES);
        assert!(!above.contains(&at_limit[1..]));
    }

    #[test]
    fn find_most_recent_session_filters_by_cwd_and_picks_the_newest() {
        use std::time::{Duration, SystemTime};
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let older = tmp.path().join("a.jsonl");
        let newer = tmp.path().join("b.jsonl");
        let other = tmp.path().join("c.jsonl");
        // Stamp explicit, ordered mtimes from ONE fixed base: "newest" must be decided by the
        // fixture, not by how finely the filesystem distinguishes two back-to-back writes (a
        // sub-millisecond tie made the overall-newest pick depend on readdir order), and never
        // by the wall clock (a clock jump between writes would reorder them).
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let write_at = |path: &std::path::Path, id: &str, cwd: &str, offset: Duration| {
            std::fs::write(
                path,
                format!("{}\n", serialize_entry(&header(id, Some(3), cwd))),
            )
            .expect("write");
            std::fs::File::options()
                .write(true)
                .open(path)
                .expect("open")
                .set_modified(base + offset)
                .expect("mtime");
        };
        write_at(&older, "old", &dir, Duration::from_secs(10));
        write_at(&newer, "new", &dir, Duration::from_secs(20));
        write_at(&other, "other", "/somewhere/else", Duration::from_secs(30));
        assert_eq!(
            find_most_recent_session(&dir, Some(&CwdFilter::shared_dir(&dir))).as_deref(),
            Some(newer.to_string_lossy().as_ref())
        );
        assert_eq!(
            find_most_recent_session(&dir, None).as_deref(),
            Some(other.to_string_lossy().as_ref())
        );
        assert_eq!(
            find_most_recent_session(&dir, Some(&CwdFilter::shared_dir("/somewhere/else")))
                .as_deref(),
            Some(other.to_string_lossy().as_ref())
        );
    }

    #[test]
    fn an_empty_existing_file_is_initialized_and_a_corrupt_one_is_refused() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let empty = tmp.path().join("empty.jsonl");
        std::fs::write(&empty, "").expect("write");
        let manager = SessionManager::open(
            &empty.to_string_lossy(),
            Some(&dir),
            None,
            Some(NewSessionOptions {
                id: Some("kept-id".to_owned()),
                ..Default::default()
            }),
        )
        .expect("open");
        assert_eq!(manager.session_id(), "kept-id");
        assert_eq!(load_entries_from_file(&empty.to_string_lossy()).len(), 1);
        let corrupt = tmp.path().join("corrupt.jsonl");
        std::fs::write(&corrupt, "not json\n").expect("write");
        let error = SessionManager::open(&corrupt.to_string_lossy(), Some(&dir), None, None)
            .expect_err("corrupt session refused");
        assert_eq!(
            error,
            format!(
                "Session file is not a valid {} session: {}",
                app_name(),
                corrupt.to_string_lossy()
            )
        );
        assert_eq!(
            std::fs::read_to_string(&corrupt).expect("unchanged"),
            "not json\n"
        );
    }

    #[test]
    fn load_entries_from_file_rejects_a_file_without_a_header() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("x.jsonl");
        std::fs::write(
            &path,
            format!(
                "{}\n",
                serialize_entry(&json!({ "type": "message", "id": "a" }))
            ),
        )
        .expect("write");
        assert!(load_entries_from_file(&path.to_string_lossy()).is_empty());
        assert!(load_entries_from_file("/definitely/not/here.jsonl").is_empty());
    }

    #[test]
    fn usage_totals_track_the_latest_cache_hit_rate() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        assert_eq!(manager.usage_totals().latest_cache_hit_rate, None);
        manager.append_message(json!({ "role": "assistant", "content": [], "usage": { "input": 10, "output": 1, "cacheRead": 30, "cacheWrite": 0 } }));
        assert_eq!(manager.usage_totals().latest_cache_hit_rate, Some(75.0));
        let projected = manager.extension_usage_totals();
        let totals = manager.usage_totals();
        assert_eq!(projected["latestCacheHitRate"], json!(75.0));
        assert_eq!(projected["input"], json!(totals.input));
        assert_eq!(projected["output"], json!(totals.output));
        assert_eq!(projected["cacheRead"], json!(totals.cache_read));
        assert_eq!(projected["cacheWrite"], json!(totals.cache_write));
        assert_eq!(projected["cost"], json!(totals.cost));
        manager.append_message(json!({ "role": "assistant", "content": [], "usage": { "input": 0, "output": 1, "cacheRead": 0, "cacheWrite": 0 } }));
        assert_eq!(manager.usage_totals().latest_cache_hit_rate, None);
        assert_eq!(
            manager.extension_usage_totals()["latestCacheHitRate"],
            Value::Null
        );
    }

    #[test]
    fn every_persisted_write_path_reserves_the_session_file() {
        static RESERVED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        let _ = crate::session_write_reservation::install_session_write_reservation(|path| {
            RESERVED
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(path.to_owned());
        });
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        let session_file = manager.session_file().expect("session file").to_owned();
        let count = |path: &str| {
            RESERVED
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .filter(|reserved| reserved.as_str() == path)
                .count()
        };
        assert_eq!(count(&session_file), 1);
        manager.append_message(json!({ "role": "assistant", "content": [] }));
        let after_flush = count(&session_file);
        assert!(after_flush >= 3);
        manager.append_message(json!({ "role": "user", "content": "next", "timestamp": 2 }));
        assert_eq!(count(&session_file), after_flush + 1);
        let before_open = count(&session_file);
        drop(SessionManager::open(&session_file, Some(&dir), None, None).expect("open"));
        assert!(count(&session_file) >= before_open + 2);
    }

    #[test]
    fn large_strings_stay_resident_out_of_line_but_persist_and_read_in_full() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        let large = "L".repeat(40 * 1024);
        let entry = manager.append_message(
            json!({ "role": "assistant", "content": [{ "type": "text", "text": large }] }),
        );
        let id = entry["id"].as_str().expect("id").to_owned();
        let resident = manager.file_entries.last().expect("resident entry");
        assert!(
            resident["message"]["content"][0]["text"]
                .as_str()
                .expect("text")
                .starts_with(crate::session_resident_store::RESIDENT_STRING_PREFIX)
        );
        assert_eq!(
            manager.entry(&id).expect("entry")["message"]["content"][0]["text"],
            Value::from(large.clone())
        );
        let persisted = load_entries_from_file(manager.session_file().expect("file"));
        assert_eq!(
            persisted.last().expect("persisted")["message"]["content"][0]["text"],
            Value::from(large)
        );
        assert_eq!(manager.resident_store_stats().blob_count, 1);
    }

    #[test]
    fn write_materialization_borrows_plain_entries() {
        let manager = SessionManager::in_memory("/tmp", None, None);
        let entry = json!({"message": {"content": ["plain"]}});
        assert!(matches!(
            manager.materialize_for_write(&entry),
            std::borrow::Cow::Borrowed(value) if std::ptr::eq(value, &entry)
        ));
    }

    #[test]
    fn memory_only_write_retains_unresolvable_tokens_alongside_recovered_text() {
        use crate::session_resident_store::RESIDENT_STRING_PREFIX;

        let mut manager = SessionManager::in_memory("/tmp", None, None);
        let literal = format!("{RESIDENT_STRING_PREFIX}not-a-hash");
        let text = "x".repeat(32 * 1024);
        let entry = manager.append_message(json!({"role":"user","content":[literal, text]}));
        let materialized = manager.materialize_for_write(manager.file_entries.last().expect("row"));
        assert_eq!(materialized.as_ref(), &entry);
    }

    #[test]
    fn missing_memory_only_blob_cannot_be_repaired_from_disk() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        manager.append_message(json!({"role":"user","content":"q".repeat(32768)}));
        let row = manager.file_entries.last().expect("row");
        let text = row["message"]["content"].as_str().expect("token");
        assert!(text.starts_with(crate::session_resident_store::RESIDENT_STRING_PREFIX));
        manager.resident_store.clear_in_memory();
        assert_eq!(manager.materialize_for_write(row).as_ref(), row);
    }

    #[test]
    fn write_materialization_preserves_append_and_load_byte_boundaries() {
        use crate::session_resident_store::RESIDENT_STRING_PREFIX;
        for size in [1023, 1024, 32767, 32768, 4 * 1024 * 1024] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let dir = tmp.path().to_str().expect("dir");
            let mut manager = SessionManager::create(dir, Some(dir), None);
            manager.persist_header_now().expect("flush");
            let entry = manager.append_message(json!({"role":"user","content":"x".repeat(size)}));
            let tokenized = |m: &SessionManager| {
                m.file_entries.last().expect("row")["message"]["content"]
                    .as_str()
                    .expect("text")
                    .starts_with(RESIDENT_STRING_PREFIX)
            };
            assert_eq!(tokenized(&manager), size >= 32768);
            let file = manager.session_file().expect("file").to_owned();
            drop(manager);
            let reopened = SessionManager::open(&file, Some(dir), None, None).expect("reopen");
            assert_eq!(tokenized(&reopened), size >= 1024);
            let row = reopened.file_entries.last().expect("row");
            assert_eq!(reopened.materialize_for_write(row).as_ref(), &entry);
        }
    }

    #[test]
    fn spilled_entry_rewrites_and_journals_the_authoritative_bytes() {
        use crate::session_recovery_identity::RecoveryCarrier;
        use crate::session_resident_store::RESIDENT_STRING_PREFIX;
        use crate::session_transcript_journal::TranscriptTransition;

        enum Backing {
            Intact,
            Deleted,
            Corrupt,
        }
        for backing in [Backing::Intact, Backing::Deleted, Backing::Corrupt] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let dir = tmp.path().to_str().expect("dir");
            let mut manager = SessionManager::create(dir, Some(dir), None);
            // A normal non-compact manager has no captured base: its snapshot owns row bytes.
            manager.captures_transcript_base = false;
            manager.persist_header_now().expect("flush");
            drop(manager.begin_transcript_journal());
            let owner = RecoveryCarrier {
                message_id: "owner".into(),
                epoch: "epoch".into(),
                durable_entry_id: None,
            };
            let entry = manager.append_owned_message_with_recovery(
                json!({"role":"user","content":[{"type":"text","text":"a".repeat(32768)},
                    {"type":"text","text":"b".repeat(32768)}],"timestamp":1}),
                None,
                Some(&owner),
            );
            let id = entry["id"].as_str().expect("id");
            let file = manager.session_file().expect("file").to_owned();
            let original = std::fs::read_to_string(&file).expect("original JSONL");
            let line = original.lines().next_back().expect("disk row");
            assert_eq!(line, serialize_entry(&entry));
            let live = manager.drain_transcript();
            assert!(matches!(live.as_slice(), [TranscriptTransition::Append {
                id: row, entry: Some(bytes), owning_message_id: Some(message),
                recovery_epoch: Some(epoch), ..
            }] if row == id && bytes == line && message == "owner" && epoch == "epoch"));
            manager.resident_store.spill_resident();
            let row = manager.file_entries.last().expect("mirror");
            let hash = row["message"]["content"][1]["text"]
                .as_str()
                .expect("token")
                .strip_prefix(RESIDENT_STRING_PREFIX)
                .expect("externalized");
            let dir_path = manager.blobs_dir().expect("blob dir");
            let blob = Path::new(&dir_path).join(format!("{hash}.blob"));
            assert!(blob.is_file());
            assert_eq!(manager.resident_store_stats().blob_count, 0);
            match backing {
                Backing::Intact => {}
                Backing::Deleted => std::fs::remove_file(&blob).expect("delete fixture blob"),
                Backing::Corrupt => std::fs::write(&blob, b"{}").expect("damage blob"),
            }

            // A no-op rewrite would also leave matching bytes. Whitespace on disk is valid
            // JSONL but can only disappear if the real rewrite replaced its contents.
            std::fs::write(&file, original.replacen('{', "{ ", 1)).expect("mark disk input");
            use sha2::{Digest, Sha256};
            let hash_bytes = |data: &[u8]| hex::encode(Sha256::digest(data));
            let spilled_hash = hash.to_owned();
            let marked = std::fs::read(&file).expect("marked file");
            let spill_bytes = match std::fs::read(&blob) {
                Ok(data) => Some(data.len()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => panic!("read spill: {e}"),
            };
            manager.rewrite_file();
            assert_eq!(manager.last_persistence_error(), None);
            assert_eq!(std::fs::read(&file).expect("rewrite"), original.as_bytes());
            let snapshot = manager.begin_transcript_journal();
            let mut rows = snapshot.iter().filter_map(|transition| match transition {
                TranscriptTransition::Append { id: row, entry, .. } if row == id => {
                    Some(entry.as_deref())
                }
                _ => None,
            });
            let journal_row = rows.next().flatten().expect("snapshot append");
            let [
                TranscriptTransition::Append {
                    entry: Some(append),
                    ..
                },
            ] = live.as_slice()
            else {
                panic!("missing live append")
            };
            eprintln!(
                "RP2_OWNER {}",
                serde_json::json!({"tag": "spill", "argv": maho_support::args_lossy().collect::<Vec<_>>(), "exe": std::env::current_exe().expect("current test executable"), "data": {"id":id,"resident":manager.resident_store_stats().blob_count,"blob":spilled_hash,"backingBytes":spill_bytes,"original":hash_bytes(original.as_bytes()),"marked":hash_bytes(&marked),"rewritten":hash_bytes(&std::fs::read(&file).expect("rewrite")),"diskRow":hash_bytes(line.as_bytes()),"append":hash_bytes(append.as_bytes()),"snapshot":hash_bytes(journal_row.as_bytes()),"rowBytes":line.len()}})
            );
            assert_eq!(journal_row, line);
            assert_eq!(rows.next(), None);
            drop(manager);
            let reopened = SessionManager::open(&file, Some(dir), None, None).expect("reopen");
            assert_eq!(reopened.entry(id).as_ref(), Some(&entry));
        }
    }

    #[test]
    fn reopened_context_and_typed_branch_match_the_full_view_without_materializing_the_history() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut writer = SessionManager::create(&dir, Some(&dir), None);
        let root = writer.append_message(
            json!({ "role": "user", "content": "x".repeat(64 * 1024), "timestamp": 1 }),
        );
        writer.append_message(json!({ "role": "assistant", "content": [{ "type": "text", "text": "y".repeat(40 * 1024) }], "provider": "p", "model": "m", "timestamp": 2 }));
        writer.append_thinking_level_change("high", None);
        writer.append_compaction(
            "digest",
            root["id"].as_str().expect("root"),
            1000,
            None,
            None,
            None,
        );
        writer.append_message(json!({ "role": "user", "content": "after", "timestamp": 3 }));
        let path = writer.session_file().expect("session file").to_owned();
        let expected_context = writer.current_context();
        let expected_entries = writer.current_context_entries();
        let expected_thinking: Vec<Value> = writer
            .current_branch()
            .into_iter()
            .filter(|entry| entry["type"] == "thinking_level_change")
            .collect();
        drop(writer);

        let manager = SessionManager::open(&path, Some(&dir), None, None).expect("reopen");
        assert_eq!(
            manager.resident_store_stats().blob_count,
            0,
            "loaded strings are spilled"
        );
        let context = manager.current_context();
        assert_eq!(context.messages, expected_context.messages);
        assert_eq!(context.entry_ids, expected_context.entry_ids);
        assert_eq!(context.thinking_level, "high");
        assert_eq!(context.model, expected_context.model);
        assert_eq!(manager.current_context_entries(), expected_entries);
        assert_eq!(
            manager.current_branch_of_types(&["thinking_level_change"]),
            expected_thinking
        );
        assert!(!manager.has_materialized_view());
        assert_eq!(manager.entries().len(), 5);
    }

    #[test]
    fn latest_branch_after_of_types_matches_the_filtered_branch_suffix() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        manager.append_custom(
            "goal-continuation-stopped",
            Some(json!({ "reason": "old", "at": 1 })),
        );
        let start =
            manager.append_message(json!({ "role": "user", "content": "go", "timestamp": 1 }));
        let start = start["id"].as_str().expect("start id").to_owned();
        manager.append_message(json!({ "role": "user", "content": "more", "timestamp": 2 }));
        manager.append_custom(
            "goal-continuation-stopped",
            Some(json!({ "reason": "new", "at": 2 })),
        );
        let branch = manager.branch(None);
        let customs = |entries: &[Value]| -> Vec<Value> {
            entries
                .iter()
                .filter(|entry| entry["type"] == "custom")
                .cloned()
                .collect()
        };
        let position = branch
            .iter()
            .position(|entry| entry["id"] == start.as_str())
            .expect("start on branch");
        assert_eq!(
            manager.latest_branch_after_of_types(Some(&start), &["custom"]),
            Some(customs(&branch[position + 1..]))
        );
        assert_eq!(
            manager.latest_branch_after_of_types(None, &["custom"]),
            Some(customs(&branch[..]))
        );
        assert_eq!(
            manager.latest_branch_after_of_types(Some("missing"), &["custom"]),
            None
        );
    }

    #[test]
    fn typed_scans_on_a_large_session_match_entries_without_materializing_the_history() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut writer = SessionManager::create(&dir, Some(&dir), None);
        writer.append_message(
            json!({ "role": "user", "content": "x".repeat(64 * 1024), "timestamp": 1 }),
        );
        writer.append_custom("work-custody", Some(json!({ "id": "w" })));
        writer.append_message(json!({ "role": "user", "content": "small", "timestamp": 2 }));
        let path = writer.session_file().expect("session file").to_owned();
        drop(writer);
        let manager = SessionManager::open(&path, Some(&dir), None, None).expect("reopen");

        let custom = manager.entries_of_types(&["custom"]);
        let mut visited = Vec::new();
        manager.for_each_entry(&|_| true, &mut |entry| visited.push(entry));

        let all = manager.entries();
        assert_eq!(
            custom,
            all.iter()
                .filter(|entry| entry["type"] == "custom")
                .cloned()
                .collect::<Vec<_>>()
        );
        assert_eq!(visited, all);
        manager.drop_materialized_cache();
        manager.entries_of_types(&["custom"]);
        manager.for_each_entry(&|_| true, &mut |_| {});
        assert!(!manager.has_materialized_view());
    }

    #[test]
    fn current_context_model_matches_the_built_context_model() {
        let check = |manager: &SessionManager| {
            let model = manager.current_context_model();
            assert_eq!(model, manager.current_context().model);
            model
        };
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        assert_eq!(check(&manager), None);
        let first =
            manager.append_message(json!({ "role": "user", "content": "go", "timestamp": 1 }));
        check(&manager);
        manager.append_model_change("anthropic", "claude-a", None, None);
        assert_eq!(
            check(&manager),
            Some(("anthropic".to_owned(), "claude-a".to_owned()))
        );
        manager.append_message(json!({
            "role": "assistant", "content": [], "provider": "openai", "model": "gpt-x", "timestamp": 2
        }));
        check(&manager);
        manager.append_model_change(
            "openai",
            "gpt-y",
            Some("fallback"),
            Some(("anthropic", "claude-a")),
        );
        check(&manager);
        manager.append_model_change("anthropic", "claude-a", Some("fallback-revert"), None);
        check(&manager);
        manager
            .set_leaf(first["id"].as_str())
            .expect("leaf on the path");
        check(&manager);
        manager.reset_leaf();
        assert_eq!(check(&manager), None);
    }

    #[test]
    fn has_custom_entry_matches_the_entries_scan_on_a_spilled_trimmed_session() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        manager.append_custom("pending-input-transition", Some(json!({ "id": "p" })));
        manager.append_message(
            json!({ "role": "user", "content": "x".repeat(64 * 1024), "timestamp": 1 }),
        );
        manager.append_custom_message("wake", json!("payload"), false, None);
        manager.append_message(
            json!({ "role": "assistant", "content": [], "provider": "p", "model": "m" }),
        );
        let kept =
            manager.append_message(json!({ "role": "user", "content": "kept", "timestamp": 2 }));
        let kept_id = kept["id"].as_str().expect("kept id").to_owned();
        manager.append_compaction("digest", &kept_id, 10, None, None, None);
        let scan = |manager: &SessionManager, custom_type: &str| {
            manager.entries().iter().any(|entry| {
                entry.get("type").and_then(Value::as_str) == Some("custom")
                    && entry.get("customType").and_then(Value::as_str) == Some(custom_type)
            })
        };
        let path = manager.session_file().expect("session file").to_owned();
        let reopened = SessionManager::open(&path, Some(&dir), None, None).expect("reopen");
        for manager in [&manager, &reopened] {
            for custom_type in ["pending-input-transition", "wake", "missing"] {
                assert_eq!(
                    manager.has_custom_entry(custom_type),
                    scan(manager, custom_type),
                    "{custom_type}"
                );
            }
            assert!(manager.has_custom_entry("pending-input-transition"));
        }
    }

    #[test]
    fn resident_keep_predicates_select_the_same_entries_as_filtering_the_materialized_history() {
        const MARKER: &str = "[tool_search:activated";
        let marker_or_token = |entry: &Value| {
            entry.to_string().contains(MARKER)
                || crate::session_resident_store::contains_resident_token(entry)
        };
        let user = |entry: &Value| entry["type"] == "message" && entry["message"]["role"] == "user";
        let restored = |entry: &Value| {
            entry["type"] == "custom"
                || (entry["type"] == "message" && entry["message"]["role"] == "assistant")
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        manager.append_message(
            json!({ "role": "user", "content": "x".repeat(64 * 1024), "timestamp": 1 }),
        );
        manager.append_message(json!({
            "role": "assistant",
            "content": [{ "type": "text", "text": "a".repeat(64 * 1024) }],
            "provider": "p",
            "model": "m"
        }));
        // Markers inside strings the store tokenizes: 64 KiB always, 2 KiB once reloaded.
        manager.append_message(json!({
            "role": "user",
            "content": format!("{MARKER}]{}", "m".repeat(64 * 1024)),
            "timestamp": 2
        }));
        manager.append_custom("rule-activation", Some(json!({ "note": "r".repeat(2048) })));
        manager.append_custom(
            "tool-search-note",
            Some(json!({ "note": format!("{MARKER}]{}", "k".repeat(2048)) })),
        );
        let kept =
            manager.append_message(json!({ "role": "user", "content": "kept", "timestamp": 3 }));
        let kept_id = kept["id"].as_str().expect("kept id").to_owned();
        manager.append_compaction("digest", &kept_id, 10, None, None, None);
        manager.append_message(json!({ "role": "user", "content": "after", "timestamp": 4 }));
        let path = manager.session_file().expect("session file").to_owned();
        let reopened = SessionManager::open(&path, Some(&dir), None, None).expect("reopen");
        let predicates: [&dyn Fn(&Value) -> bool; 3] = [&marker_or_token, &user, &restored];
        for manager in [&manager, &reopened] {
            let all = manager.entries();
            for (index, &keep) in predicates.iter().enumerate() {
                let mut visited = Vec::new();
                manager.for_each_entry(keep, &mut |entry| visited.push(entry));
                // The scan filters the materialized entries again, as the tool-search scan does.
                let marker_kept = |entries: Vec<Value>| -> Vec<Value> {
                    if index == 0 {
                        entries
                            .into_iter()
                            .filter(|entry| entry.to_string().contains(MARKER))
                            .collect()
                    } else {
                        entries
                    }
                };
                let expected = all.iter().filter(|&entry| keep(entry)).cloned().collect();
                assert_eq!(
                    marker_kept(visited),
                    marker_kept(expected),
                    "predicate {index}"
                );
            }
            let markers = all
                .iter()
                .filter(|entry| entry.to_string().contains(MARKER))
                .count();
            assert_eq!(markers, 2);
        }
        assert!(
            manager.mirror_trimmed,
            "compaction trims the resident mirror"
        );
    }

    #[test]
    fn loaded_entries_keep_their_values_after_capacity_is_trimmed() {
        let mut value = json!({ "b": [1, { "c": "d" }], "a": { "z": null, "y": 2.5 } });
        let original = value.clone();
        shrink_json_to_fit(&mut value);
        assert_eq!(value, original);
        assert_eq!(
            serde_json::to_string(&value).expect("json"),
            serde_json::to_string(&original).expect("json")
        );
    }

    #[test]
    fn compaction_trims_the_resident_mirror_while_full_history_stays_readable() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        manager.append_message(json!({ "role": "user", "content": "old", "timestamp": 1 }));
        manager.append_message(
            json!({ "role": "assistant", "content": [], "provider": "p", "model": "m" }),
        );
        manager.append_thinking_level_change("high", None);
        let kept =
            manager.append_message(json!({ "role": "user", "content": "kept", "timestamp": 2 }));
        let kept_id = kept["id"].as_str().expect("kept id").to_owned();
        manager.append_compaction("digest", &kept_id, 10, None, None, None);
        let after =
            manager.append_message(json!({ "role": "user", "content": "after", "timestamp": 3 }));
        // Pre-compaction messages leave the mirror; non-message settings entries stay.
        assert_eq!(manager.file_entries.len(), 5);
        assert_eq!(manager.entries().len(), 6);
        let first_id = manager.entries()[0]["id"]
            .as_str()
            .expect("first id")
            .to_owned();
        assert_eq!(
            manager.entry(&first_id).expect("full-history entry")["message"]["content"],
            "old"
        );
        let context = manager.build_context(after["id"].as_str());
        // The compaction pins the first user message ahead of its summary (oh-my-openagent#9570).
        assert_eq!(context.messages.len(), 4);
        assert_eq!(context.messages[0]["content"], "old");
        assert_eq!(context.thinking_level, "high");
        manager
            .set_leaf(Some(&first_id))
            .expect("reload trimmed history");
        assert_eq!(manager.leaf_id(), Some(first_id.as_str()));
        assert_eq!(manager.file_entries.len(), 7);
    }

    #[test]
    fn whole_history_reads_leave_no_second_copy_resident() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        manager.append_message(json!({ "role": "user", "content": "a", "timestamp": 1 }));
        assert_eq!(manager.entries(), manager.branch(None));
        assert_eq!(manager.current_branch().len(), 1);
        assert!(manager.entries_cache.0.lock().expect("cache").is_none());
    }

    #[test]
    fn a_reopened_compacted_session_packs_old_entries_and_reads_them_unchanged() {
        let is_packed =
            |entry: &Value| crate::session_resident_store::unpacked_entry(entry).as_ref() != entry;
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        manager.append_message(json!({ "role": "user", "content": "old", "timestamp": 1 }));
        let call = manager.append_message(json!({
            "role": "assistant",
            "content": [
                { "type": "text", "text": "t".repeat(4 * 1024) },
                { "type": "toolCall", "id": "c1", "name": "todo", "arguments": { "z": 1, "a": 0.1 } }
            ],
            "provider": "p",
            "model": "m",
            "usage": { "input": 3, "output": 2, "cost": { "total": 0.3 } }
        }));
        let call_id = call["id"].as_str().expect("call id").to_owned();
        manager.append_message(json!({
            "role": "toolResult", "toolCallId": "c1", "toolName": "todo",
            "content": [{ "type": "text", "text": "ok" }], "details": { "phases": [] }
        }));
        manager.append_custom("note", Some(json!({ "n": 1 })));
        // An abandoned branch stays readable too.
        manager.set_leaf(Some(&call_id)).expect("leaf");
        manager.append_message(json!({ "role": "user", "content": "retry", "timestamp": 2 }));
        let kept =
            manager.append_message(json!({ "role": "user", "content": "kept", "timestamp": 3 }));
        manager.append_message(json!({
            "role": "assistant", "content": [{ "type": "text", "text": "reply" }],
            "provider": "p", "model": "m"
        }));
        manager.append_compaction(
            "digest",
            kept["id"].as_str().expect("kept id"),
            10,
            None,
            None,
            None,
        );
        let path = manager.session_file().expect("session file").to_owned();
        drop(manager);

        let bytes = std::fs::read(&path).expect("session bytes");
        let mut reopened = SessionManager::open(&path, Some(&dir), None, None).expect("open");
        let packed: Vec<&str> = reopened
            .file_entries
            .iter()
            .filter(|entry| is_packed(entry))
            .map(|entry| entry["message"]["role"].as_str().unwrap_or("custom"))
            .collect();
        assert_eq!(packed, ["assistant", "toolResult", "custom"]);

        let history: Vec<Value> = load_entries_from_file(&path)
            .into_iter()
            .map(|entry| reopened.call_keys.strip(entry))
            .filter(|entry| entry_type(entry) != "session")
            .collect();
        assert_eq!(reopened.entries(), history);
        assert_eq!(
            reopened.current_branch(),
            build_session_path(&history, reopened.leaf_id())
        );
        assert_eq!(reopened.entry(&call_id).as_ref(), Some(&history[1]));
        assert_eq!(reopened.usage_totals().input, 3);
        assert_eq!(
            reopened.find_latest_custom_data("note", &mut |data: &Value| Some(data.clone())),
            Some(json!({ "n": 1 }))
        );
        // Readers of the resident form see the blocks, not the packed text.
        let has_call = |entry: &Value| entry["message"]["content"][1]["name"] == "todo";
        let (mut in_history, mut in_branch) = (0, 0);
        reopened
            .visit_history_unmaterialized(&mut |entry| in_history += usize::from(has_call(entry)));
        reopened
            .visit_branch_unmaterialized(&mut |entry| in_branch += usize::from(has_call(entry)));
        assert_eq!((in_history, in_branch), (1, 1));
        // A visitor that names its fields gets those, and leaves the rest packed.
        let mut calls = Vec::new();
        reopened.visit_history_fields(Some(&["usage"]), &mut |entry| {
            if entry["id"] == history[1]["id"] {
                calls.push(entry["message"].clone());
            }
        });
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["usage"], history[1]["message"]["usage"]);
        assert_eq!(calls[0]["model"], "m");
        assert!(calls[0]["content"].is_string());
        assert!(reopened.has_custom_entry("note"));
        assert_eq!(
            reopened.current_branch_tail_where(&has_call, &mut |_| true),
            vec![history[1].clone()]
        );

        reopened.rewrite_file();
        assert_eq!(std::fs::read(&path).expect("rewritten bytes"), bytes);

        // Moving the leaf back into the packed range puts those entries in context again.
        reopened.set_leaf(Some(&call_id)).expect("old leaf");
        assert!(!reopened.file_entries.iter().any(is_packed));
        assert_eq!(
            reopened.current_context().messages,
            [history[0]["message"].clone(), history[1]["message"].clone()]
        );
    }

    #[test]
    fn find_latest_custom_data_matches_the_full_history_scan() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let kind = "compaction.agent-checkpoint";
        // A type long enough to be spilled to a resident token.
        let long_kind = "t".repeat(64 * 1024);
        // The reference is the scan of `entries_of_types(&["custom"])`, which re-reads the session
        // file once the mirror is trimmed; `pick` takes the newest data or the newest `n`.
        let check = |manager: &SessionManager| {
            for custom_type in [kind, long_kind.as_str(), "missing"] {
                for wanted in [None, Some(1), Some(2), Some(4), Some(5), Some(9)] {
                    let pick =
                        |data: &Value| wanted.is_none_or(|n| data["n"] == n).then(|| data.clone());
                    let expected = manager
                        .entries_of_types(&["custom"])
                        .into_iter()
                        .rev()
                        .filter(|entry| entry["customType"] == custom_type)
                        .find_map(|entry| entry.get("data").and_then(&pick));
                    assert_eq!(
                        manager
                            .find_latest_custom_data(custom_type, &mut |data: &Value| pick(data)),
                        expected,
                        "type {} wanted {wanted:?}",
                        custom_type.len()
                    );
                }
            }
        };
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        check(&manager);
        manager.append_custom(kind, Some(json!({ "n": 1 })));
        let user =
            manager.append_message(json!({ "role": "user", "content": "old", "timestamp": 1 }));
        let user_id = user["id"].as_str().expect("user id").to_owned();
        manager.append_message(
            json!({ "role": "assistant", "content": [], "provider": "p", "model": "m" }),
        );
        manager.append_custom(kind, Some(json!({ "n": 2, "big": "x".repeat(64 * 1024) })));
        manager.append_custom("other", Some(json!({ "n": 4 })));
        manager.append_custom(&long_kind, Some(json!({ "n": 5 })));
        manager.append_custom(kind, Some(json!("scalar")));
        manager.append_custom(kind, None);
        check(&manager);
        // A branch off an older entry: the lookup spans the whole history, not the current branch.
        manager.set_leaf(Some(&user_id)).expect("leaf");
        manager.append_custom(kind, Some(json!({ "n": 4 })));
        let kept =
            manager.append_message(json!({ "role": "user", "content": "kept", "timestamp": 2 }));
        let kept_id = kept["id"].as_str().expect("kept id").to_owned();
        manager.append_compaction("digest", &kept_id, 10, None, None, None);
        assert!(
            manager.mirror_trimmed,
            "compaction trims the resident mirror"
        );
        check(&manager);
        manager.append_custom(kind, Some(json!({ "n": 9 })));
        check(&manager);
        // Spilled strings are read back from their blobs.
        manager.resident_store.spill_resident();
        check(&manager);
        let path = manager.session_file().expect("session file").to_owned();
        drop(manager);
        let mut reopened = SessionManager::open(&path, Some(&dir), None, None).expect("open");
        assert!(!reopened.mirror_trimmed);
        check(&reopened);
        let kept =
            reopened.append_message(json!({ "role": "user", "content": "again", "timestamp": 3 }));
        let kept_id = kept["id"].as_str().expect("kept id").to_owned();
        reopened.append_message(
            json!({ "role": "assistant", "content": [], "provider": "p", "model": "m" }),
        );
        reopened.append_compaction("digest", &kept_id, 10, None, None, None);
        assert!(
            reopened.mirror_trimmed,
            "compaction trims the reopened mirror"
        );
        check(&reopened);
        reopened.append_custom(kind, Some(json!({ "n": 1 })));
        check(&reopened);
    }

    #[test]
    fn for_each_entry_rev_is_the_reversed_forward_scan() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        // The reference is `for_each_entry` reversed, cut where `visit` breaks.
        let check = |manager: &SessionManager| {
            let keeps: [&dyn Fn(&Value) -> bool; 3] = [
                &|_: &Value| true,
                &|entry: &Value| entry_type(entry) == "message",
                &|entry: &Value| entry_type(entry) == "custom",
            ];
            for (index, keep) in keeps.into_iter().enumerate() {
                let mut forward = Vec::new();
                manager.for_each_entry(keep, &mut |entry| forward.push(entry));
                forward.reverse();
                for stop in [1, 2, 5, usize::MAX] {
                    let mut visited = Vec::new();
                    manager.for_each_entry_rev(keep, &mut |entry| {
                        visited.push(entry);
                        if visited.len() == stop {
                            std::ops::ControlFlow::Break(())
                        } else {
                            std::ops::ControlFlow::Continue(())
                        }
                    });
                    assert_eq!(
                        visited,
                        forward[..stop.min(forward.len())].to_vec(),
                        "keep {index} stop {stop}"
                    );
                }
            }
        };
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        check(&manager);
        let user =
            manager.append_message(json!({ "role": "user", "content": "old", "timestamp": 1 }));
        let user_id = user["id"].as_str().expect("user id").to_owned();
        manager.append_message(json!({
            "role": "assistant",
            "content": [{ "type": "text", "text": "a".repeat(64 * 1024) }],
            "provider": "p",
            "model": "m"
        }));
        manager.append_custom("note", Some(json!({ "big": "x".repeat(64 * 1024) })));
        check(&manager);
        // A branch off an older entry: the walk spans the whole history, not the current branch.
        manager.set_leaf(Some(&user_id)).expect("leaf");
        manager.append_custom("note", Some(json!({ "n": 2 })));
        let kept =
            manager.append_message(json!({ "role": "user", "content": "kept", "timestamp": 2 }));
        let kept_id = kept["id"].as_str().expect("kept id").to_owned();
        manager.append_compaction("digest", &kept_id, 10, None, None, None);
        assert!(
            manager.mirror_trimmed,
            "compaction trims the resident mirror"
        );
        check(&manager);
        manager.append_message(json!({ "role": "user", "content": "after", "timestamp": 3 }));
        manager.resident_store.spill_resident();
        check(&manager);
        let path = manager.session_file().expect("session file").to_owned();
        drop(manager);
        let mut reopened = SessionManager::open(&path, Some(&dir), None, None).expect("open");
        assert!(!reopened.mirror_trimmed);
        check(&reopened);
        let kept =
            reopened.append_message(json!({ "role": "user", "content": "again", "timestamp": 4 }));
        let kept_id = kept["id"].as_str().expect("kept id").to_owned();
        reopened.append_compaction("digest", &kept_id, 10, None, None, None);
        assert!(
            reopened.mirror_trimmed,
            "compaction trims the reopened mirror"
        );
        check(&reopened);
    }

    #[test]
    fn latest_branch_after_of_types_matches_the_branch_on_a_trimmed_mirror() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        let old =
            manager.append_message(json!({ "role": "user", "content": "old", "timestamp": 1 }));
        let old_id = old["id"].as_str().expect("old id").to_owned();
        manager.append_message(
            json!({ "role": "assistant", "content": [], "provider": "p", "model": "m" }),
        );
        let kept =
            manager.append_message(json!({ "role": "user", "content": "kept", "timestamp": 2 }));
        let kept_id = kept["id"].as_str().expect("kept id").to_owned();
        manager.append_compaction("digest", &kept_id, 10, None, None, None);
        manager.append_custom(
            "goal-continuation-stopped",
            Some(json!({ "reason": "stopped", "at": 3 })),
        );
        assert!(
            manager.mirror_trimmed,
            "compaction trims the resident mirror"
        );
        // The reference: filter `branch(None)` after the start id, `None` when it is not on it.
        let expected = |after: &str| -> Option<Vec<Value>> {
            let branch = manager.branch(None);
            let start = branch.iter().position(|entry| entry["id"] == after)? + 1;
            Some(
                branch[start..]
                    .iter()
                    .filter(|entry| entry["type"] == "custom")
                    .cloned()
                    .collect(),
            )
        };
        for after in [old_id.as_str(), kept_id.as_str()] {
            assert_eq!(
                manager.latest_branch_after_of_types(Some(after), &["custom"]),
                expected(after),
                "start {after}"
            );
        }
        assert_eq!(
            manager
                .latest_branch_after_of_types(Some(&kept_id), &["custom"])
                .map(|entries| entries.len()),
            Some(1)
        );
    }

    #[test]
    fn current_branch_has_entry_matches_the_default_over_get_branch() {
        // The ext-api `has_entry` default over `get_branch()` (`SessionEntry.id` is `""` when
        // the entry has no string id).
        let default = |manager: &SessionManager, id: &str| {
            manager
                .current_branch()
                .iter()
                .any(|entry| entry["id"].as_str().unwrap_or_default() == id)
        };
        let id = |entry: &Value| entry["id"].as_str().expect("id").to_owned();
        let check = |manager: &SessionManager, ids: &[&str], label: &str| {
            for &candidate in ids {
                assert_eq!(
                    manager.current_branch_has_entry(candidate),
                    default(manager, candidate),
                    "{label}: {candidate}"
                );
            }
        };

        let mut plain = SessionManager::in_memory("/tmp", None, None);
        assert!(!plain.current_branch_has_entry(""));
        let root =
            id(&plain.append_message(json!({ "role": "user", "content": "a", "timestamp": 1 })));
        let off =
            id(&plain.append_message(json!({ "role": "user", "content": "b", "timestamp": 2 })));
        plain
            .set_leaf(Some(root.as_str()))
            .expect("branch from root");
        let leaf =
            id(&plain.append_message(json!({ "role": "user", "content": "c", "timestamp": 3 })));
        assert!(
            plain.contains_entry(&off),
            "off is present but off the branch"
        );
        assert!(plain.current_branch_has_entry(&root));
        assert!(plain.current_branch_has_entry(&leaf));
        assert!(!plain.current_branch_has_entry(&off));
        check(
            &plain,
            &[root.as_str(), off.as_str(), leaf.as_str(), "missing", ""],
            "plain",
        );
        plain.reset_leaf();
        assert!(!plain.current_branch_has_entry(&root));
        check(&plain, &[root.as_str(), leaf.as_str(), ""], "null leaf");

        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut trimmed = SessionManager::create(&dir, Some(&dir), None);
        let old =
            id(&trimmed
                .append_message(json!({ "role": "user", "content": "old", "timestamp": 1 })));
        let assistant = id(&trimmed.append_message(
            json!({ "role": "assistant", "content": [], "provider": "p", "model": "m" }),
        ));
        let kept =
            id(&trimmed
                .append_message(json!({ "role": "user", "content": "kept", "timestamp": 2 })));
        trimmed.append_compaction("digest", &kept, 10, None, None, None);
        let off =
            id(&trimmed
                .append_message(json!({ "role": "user", "content": "off", "timestamp": 3 })));
        trimmed
            .set_leaf(Some(kept.as_str()))
            .expect("branch from kept");
        let after =
            id(&trimmed
                .append_message(json!({ "role": "user", "content": "after", "timestamp": 4 })));
        assert!(
            trimmed.mirror_trimmed,
            "the compaction trims the resident mirror"
        );
        assert!(!trimmed.contains_entry(&old), "old is trimmed");
        assert!(
            trimmed.contains_entry(&off),
            "off is present but off the branch"
        );
        let ids = [
            old.as_str(),
            assistant.as_str(),
            kept.as_str(),
            off.as_str(),
            after.as_str(),
            "missing",
            "",
        ];
        // An indexed leaf: the trimmed, re-linked branch, which no longer reaches `old`.
        assert!(!trimmed.current_branch_has_entry(&old));
        assert!(!trimmed.current_branch_has_entry(&off));
        assert!(trimmed.current_branch_has_entry(&kept));
        check(&trimmed, &ids, "trimmed, indexed leaf");
        // A leaf the mirror does not index: the branch comes from the full on-disk history.
        trimmed.leaf_id = Some(old.clone());
        assert!(trimmed.current_branch_has_entry(&old));
        assert!(!trimmed.current_branch_has_entry(&kept));
        check(&trimmed, &ids, "trimmed, unindexed leaf");
    }

    #[test]
    fn entries_after_refuses_a_skip_that_predates_a_mirror_trim() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        for _ in 0..4 {
            manager.append_thinking_level_change("high", None);
        }
        manager.append_message(json!({ "role": "user", "content": "a", "timestamp": 1 }));
        manager.append_message(
            json!({ "role": "assistant", "content": [], "provider": "p", "model": "m" }),
        );
        let skip = manager.get_entry_count();
        manager.append_message(json!({ "role": "user", "content": "dropped", "timestamp": 2 }));
        let kept =
            manager.append_message(json!({ "role": "user", "content": "kept", "timestamp": 3 }));
        manager.append_compaction(
            "digest",
            kept["id"].as_str().expect("kept id"),
            10,
            None,
            None,
            None,
        );
        assert!(manager.entries_after(skip).is_none());
        let after_trim = manager.get_entry_count();
        manager.append_message(json!({ "role": "user", "content": "after", "timestamp": 4 }));
        assert_eq!(
            manager
                .entries_after(after_trim)
                .expect("resident tail")
                .len(),
            1
        );
    }

    #[test]
    fn in_memory_managers_never_touch_disk() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::in_memory(&dir, None, None);
        manager.append_message(json!({ "role": "user", "content": "a", "timestamp": 1 }));
        assert!(manager.session_file().is_none());
        assert_eq!(manager.entries().len(), 1);
        assert_eq!(std::fs::read_dir(tmp.path()).expect("read_dir").count(), 0);
    }

    #[test]
    fn has_context_messages_tracks_context_entries_on_the_current_branch() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::in_memory(&dir, None, None);
        assert!(!manager.has_context_messages());
        manager.append_thinking_level_change("high", None);
        assert!(!manager.has_context_messages());
        manager.append_message(json!({ "role": "user", "content": "a", "timestamp": 1 }));
        assert!(manager.has_context_messages());
    }

    #[test]
    fn the_switch_context_check_agrees_with_the_hydrated_context_for_every_entry_shape() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::in_memory(&dir, None, None);
        let hydrated = |manager: &SessionManager| !manager.current_context().messages.is_empty();
        assert!(!manager.has_context_messages_for_switch());
        assert!(!hydrated(&manager));
        // A thinking-level change projects no context message: both checks stay false.
        manager.append_thinking_level_change("high", None);
        assert!(!manager.has_context_messages_for_switch());
        assert!(!hydrated(&manager));
        // A configuration update does project one, which plain `has_context_messages` misses.
        manager.append_configuration_update("high");
        assert!(!manager.has_context_messages());
        assert!(manager.has_context_messages_for_switch());
        assert!(hydrated(&manager));
    }

    #[test]
    fn session_file_name_id_reads_the_id_a_file_name_carries() {
        assert_eq!(
            session_file_name_id("/s/2026-01-02T03-04-05-678Z_abc-1.jsonl").as_deref(),
            Some("abc-1")
        );
        assert_eq!(
            session_file_name_id("/s/2026-01-02T03-04-05-678Z_-bad.jsonl"),
            None
        );
        assert_eq!(session_file_name_id("/s/notes.jsonl"), None);
        assert_eq!(
            session_file_name_id("/s/2026-01-02T03-04-05-678Z_abc.json"),
            None
        );
    }

    #[test]
    fn creating_a_session_at_a_named_path_adopts_the_file_name_id() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("2026-01-02T03-04-05-678Z_named-id.jsonl");
        let cwd = tmp.path().to_string_lossy().into_owned();
        let manager =
            SessionManager::open(&path.to_string_lossy(), None, Some(&cwd), None).expect("open");
        assert_eq!(manager.session_id(), "named-id");
        assert!(
            path.exists(),
            "a file-name id is caller-chosen, so the file is written eagerly"
        );
    }

    #[test]
    fn append_owned_message_stores_the_input_source_on_the_entry_only() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        let entry = manager.append_owned_message(
            json!({ "role": "user", "content": "hi" }),
            Some(maho_ext_api::InputSource::Extension),
        );
        assert_eq!(entry["inputSource"], "extension");
        assert!(entry["message"].get("inputSource").is_none());
        let plain = manager.append_owned_message(json!({ "role": "user", "content": "hi" }), None);
        assert!(plain.get("inputSource").is_none());
    }

    static COUNT_MESSAGES: crate::session_history_reduce::HistoryReducer<usize> =
        crate::session_history_reduce::HistoryReducer {
            initial: || 0,
            add: |state, entry| {
                *state += usize::from(entry.get("type").and_then(Value::as_str) == Some("message"))
            },
            keep: None,
        };

    #[test]
    fn reduce_history_folds_appended_entries_and_restarts_on_a_new_session() {
        let mut manager = SessionManager::in_memory("/tmp", None, None);
        manager.append_message(json!({ "role": "user", "content": "a" }));
        assert_eq!(manager.reduce_history(&COUNT_MESSAGES), 1);
        manager.append_message(json!({ "role": "user", "content": "b" }));
        assert_eq!(manager.reduce_history(&COUNT_MESSAGES), 2);
        manager.new_session(None);
        assert_eq!(manager.reduce_history(&COUNT_MESSAGES), 0);
    }

    #[test]
    fn filtered_history_reducers_match_unfiltered_and_skip_spilled_messages() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut writer = SessionManager::create(&dir, Some(&dir), None);
        for i in 0..8 {
            writer.append_message(json!({
                "role": "assistant",
                "content": [{ "type": "text", "text": format!("msg-{i}-{}", "x".repeat(4096)) }],
                "timestamp": i + 1,
            }));
        }
        writer.append_custom(
            crate::engine_turn_hold::SESSION_HOLD_ENTRY_TYPE,
            Some(json!({ "id": "h1", "active": true })),
        );
        writer.append_custom(
            "child-lifecycle",
            Some(json!({ "childId": "c1", "state": "done" })),
        );
        writer.append_custom(
            crate::permission_mode::PERMISSION_MODE_ENTRY,
            Some(json!({ "preset": "default" })),
        );
        writer.append_custom_message(
            crate::extensions::session_control_types::SESSION_CONTROL_DELIVERY_TYPE,
            Value::from("delivered"),
            true,
            Some(json!({
                "delivery_id": "deliv-1",
                "source": "session_control",
                "deliverAs": "steer",
            })),
        );
        let path = writer.session_file().expect("session file").to_owned();
        drop(writer);

        let reopened = SessionManager::open(&path, Some(&dir), None, None).expect("reopen");
        reopened.resident_store.spill_resident();

        let hold_filtered =
            reopened.reduce_history(&crate::engine_turn_hold::ENGINE_TURN_HOLD_HISTORY);
        let hold_unfiltered = reopened.history_reductions.reduce_unfiltered(
            &crate::engine_turn_hold::ENGINE_TURN_HOLD_HISTORY,
            &ManagerHistory(&reopened),
        );
        assert_eq!(hold_filtered.entries, hold_unfiltered.entries);
        assert_eq!(hold_filtered.entries.len(), 1);

        let lc_filtered = reopened.reduce_history(&crate::lifecycle_history::LIFECYCLE_HISTORY);
        let lc_unfiltered = reopened.history_reductions.reduce_unfiltered(
            &crate::lifecycle_history::LIFECYCLE_HISTORY,
            &ManagerHistory(&reopened),
        );
        assert_eq!(lc_filtered, lc_unfiltered);
        assert_eq!(lc_filtered.len(), 1);

        let deliv_filtered =
            reopened.reduce_history(&crate::external_admission::WRITTEN_DELIVERY_IDS);
        let deliv_unfiltered = reopened.history_reductions.reduce_unfiltered(
            &crate::external_admission::WRITTEN_DELIVERY_IDS,
            &ManagerHistory(&reopened),
        );
        assert_eq!(deliv_filtered, deliv_unfiltered);
        assert!(deliv_filtered.contains("deliv-1"));

        let run_end_filtered = reopened.reduce_history(&crate::lifecycle_history::LAST_RUN_END);
        let run_end_unfiltered = reopened.history_reductions.reduce_unfiltered(
            &crate::lifecycle_history::LAST_RUN_END,
            &ManagerHistory(&reopened),
        );
        assert_eq!(run_end_filtered, run_end_unfiltered);

        let turn_filtered = reopened.reduce_history(&crate::engine_turn_limit::ENGINE_TURN_HISTORY);
        let turn_unfiltered = reopened.history_reductions.reduce_unfiltered(
            &crate::engine_turn_limit::ENGINE_TURN_HISTORY,
            &ManagerHistory(&reopened),
        );
        assert_eq!(turn_filtered, turn_unfiltered);

        assert_eq!(
            crate::permission_mode::persisted_client_preset(
                &reopened.entries_of_types(&["custom"])
            ),
            crate::permission_mode::persisted_client_preset(&reopened.entries())
        );

        // Verify v1/v2 legacy format (version 1 + hookMessage role) migrates and matches unfiltered.
        let v1_path = tmp.path().join("legacy-v1.jsonl");
        let v1_lines = [
            json!({
                "type": "session",
                "id": "legacy-v1",
                "timestamp": "2025-01-01T00:00:00.000Z",
                "cwd": dir,
            })
            .to_string(),
            json!({
                "type": "message",
                "timestamp": "2025-01-01T00:00:01.000Z",
                "message": { "role": "hookMessage", "content": "x".repeat(4096), "timestamp": 1 },
            })
            .to_string(),
            json!({
                "type": "custom",
                "customType": "child-lifecycle",
                "timestamp": "2025-01-01T00:00:02.000Z",
                "data": { "childId": "legacy-c1", "state": "done" },
            })
            .to_string(),
            json!({
                "type": "custom",
                "customType": crate::engine_turn_hold::SESSION_HOLD_ENTRY_TYPE,
                "timestamp": "2025-01-01T00:00:03.000Z",
                "data": { "id": "legacy-h1", "active": true },
            })
            .to_string(),
            json!({
                "type": "custom_message",
                "customType": crate::extensions::session_control_types::SESSION_CONTROL_DELIVERY_TYPE,
                "content": "legacy-delivered",
                "display": true,
                "timestamp": "2025-01-01T00:00:04.000Z",
                "details": {
                    "delivery_id": "legacy-deliv-1",
                    "source": "session_control",
                    "deliverAs": "steer",
                },
            })
            .to_string(),
        ];
        std::fs::write(&v1_path, format!("{}\n", v1_lines.join("\n"))).expect("write v1");
        let legacy = SessionManager::open(&v1_path.to_string_lossy(), Some(&dir), None, None)
            .expect("open v1");
        legacy.resident_store.spill_resident();
        assert_eq!(
            legacy
                .reduce_history(&crate::engine_turn_hold::ENGINE_TURN_HOLD_HISTORY)
                .entries,
            legacy
                .history_reductions
                .reduce_unfiltered(
                    &crate::engine_turn_hold::ENGINE_TURN_HOLD_HISTORY,
                    &ManagerHistory(&legacy),
                )
                .entries
        );
        assert_eq!(
            legacy.reduce_history(&crate::lifecycle_history::LIFECYCLE_HISTORY),
            legacy.history_reductions.reduce_unfiltered(
                &crate::lifecycle_history::LIFECYCLE_HISTORY,
                &ManagerHistory(&legacy),
            )
        );
        assert_eq!(
            legacy.reduce_history(&crate::external_admission::WRITTEN_DELIVERY_IDS),
            legacy.history_reductions.reduce_unfiltered(
                &crate::external_admission::WRITTEN_DELIVERY_IDS,
                &ManagerHistory(&legacy),
            )
        );
    }

    #[test]
    fn writer_safety_preserves_text_under_truncate_delete_rename_append_rewrite_and_corrupt_blob() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut writer = SessionManager::create(&dir, Some(&dir), None);
        let big_a = format!("A-{}", "a".repeat(40 * 1024));
        let big_b = format!("B-{}", "b".repeat(8 * 1024));
        let big_c = format!("C-{}", "c".repeat(2 * 1024));
        let first = writer.append_message(json!({
            "role": "user",
            "content": big_a,
            "timestamp": 1,
        }));
        writer.append_message(json!({
            "role": "assistant",
            "content": [{ "type": "text", "text": big_b }],
            "provider": "p",
            "model": "m",
            "timestamp": 2,
        }));
        writer.append_message(json!({
            "role": "user",
            "content": big_c,
            "timestamp": 3,
        }));
        let path = writer.session_file().expect("session file").to_owned();
        let expected_entries = writer.entries();
        let expected_context = writer.current_context();
        let expected_disk = std::fs::read(&path).expect("disk bytes");
        drop(writer);

        // 1. In-place truncation (editor / sync tool / export_to_jsonl / upstream writeFileSync):
        // spilled blobs + resident store preserve 100% of text and rewrite_file restores it.
        let mut opened = SessionManager::open(&path, Some(&dir), None, None).expect("open");
        opened.resident_store.spill_resident();
        assert_eq!(opened.resident_store_stats().blob_count, 0);
        {
            let file = std::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .expect("open for truncate");
            file.set_len(0).expect("truncate in place");
        }
        assert_eq!(opened.entries(), expected_entries);
        assert_eq!(opened.current_context().messages, expected_context.messages);
        opened.rewrite_file();
        assert_eq!(opened.last_persistence_error(), None);
        let restored = std::fs::read_to_string(&path).expect("read restored");
        assert!(
            !restored.contains(crate::session_resident_store::RESIDENT_STRING_PREFIX),
            "rewrite_file must never write raw resident tokens"
        );
        assert!(
            !restored.contains(LOST_RESIDENT_TEXT),
            "rewrite_file must not drop text when blobs are intact"
        );
        assert_eq!(restored.as_bytes(), expected_disk.as_slice());

        // 2. Delete then keep working: entries stay intact and next append recreates the file
        // with 100% of prior history + the new entry.
        std::fs::remove_file(&path).expect("delete session file");
        assert_eq!(opened.entries(), expected_entries);
        opened.append_message(json!({
            "role": "user",
            "content": "after-delete",
            "timestamp": 4,
        }));
        let after_delete_disk = std::fs::read_to_string(&path).expect("recreated file");
        assert!(!after_delete_disk.contains(crate::session_resident_store::RESIDENT_STRING_PREFIX));
        assert!(!after_delete_disk.contains(LOST_RESIDENT_TEXT));
        assert!(after_delete_disk.contains("after-delete"));
        let expected_after_delete = opened.entries();

        // 3. Atomic rename over by an external writer: open manager still preserves all text.
        crate::session_file_replace::replace_file_atomically(
            Path::new(&path),
            &[b"{\"type\":\"session\",\"version\":3,\"id\":\"other\",\"timestamp\":\"2026-01-01T00:00:00.000Z\",\"cwd\":\"/tmp\"}\n"],
            None,
        )
        .expect("atomic rename over");
        assert_eq!(opened.entries(), expected_after_delete);
        opened.rewrite_file();
        assert_eq!(opened.last_persistence_error(), None);

        // 4. Corrupt / deleted .blob while session.jsonl is intact: rewrite_file recovers from
        // JSONL and never writes a raw resident token.
        if let Some(blobs_dir) = opened.blobs_dir() {
            for entry in std::fs::read_dir(&blobs_dir).expect("read blobs").flatten() {
                std::fs::write(entry.path(), b"corrupt").expect("corrupt blob");
            }
        }
        opened.rewrite_file();
        assert_eq!(opened.last_persistence_error(), None);
        let after_corrupt_blob = std::fs::read_to_string(&path).expect("after corrupt blob");
        assert!(
            !after_corrupt_blob.contains(crate::session_resident_store::RESIDENT_STRING_PREFIX)
        );
        assert!(!after_corrupt_blob.contains(LOST_RESIDENT_TEXT));

        // 5. Fork, compaction, session rename (append_session_info), and second reader.
        let fork_dir = tmp.path().join("fork");
        std::fs::create_dir_all(&fork_dir).expect("fork dir");
        let forked =
            SessionManager::fork_from(&path, &dir, Some(&fork_dir.to_string_lossy()), None)
                .expect("fork");
        assert_eq!(forked.entries(), expected_after_delete);
        drop(forked);

        opened.append_session_info(Some("renamed-session"));
        opened.append_compaction(
            "summary",
            first["id"].as_str().expect("first id"),
            500,
            None,
            None,
            None,
        );
        let post_entries = opened.entries();
        let post_context = opened.current_context();
        let second_reader = SessionManager::open(&path, Some(&dir), None, None).expect("open 2");
        assert_eq!(second_reader.entries(), post_entries);
        assert_eq!(
            second_reader.current_context().messages,
            post_context.messages
        );
    }

    #[test]
    fn bench_history_reduce_before_vs_after() {
        use std::time::Instant;

        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut writer = SessionManager::create(&dir, Some(&dir), None);
        for i in 0..400 {
            writer.append_message(json!({
                "role": "assistant",
                "content": [{ "type": "text", "text": format!("row-{i}-{}", "z".repeat(4096)) }],
                "timestamp": i + 1,
            }));
        }
        writer.append_custom(
            "child-lifecycle",
            Some(json!({ "childId": "c1", "state": "ok" })),
        );
        let path = writer.session_file().expect("session file").to_owned();
        drop(writer);

        let opened = SessionManager::open(&path, Some(&dir), None, None).expect("open");
        opened.resident_store.spill_resident();

        let t_before_reduce = Instant::now();
        let unfiltered = opened.history_reductions.reduce_unfiltered(
            &crate::lifecycle_history::LIFECYCLE_HISTORY,
            &ManagerHistory(&opened),
        );
        let before_reduce_us = t_before_reduce.elapsed().as_micros();

        let t_after_reduce = Instant::now();
        let filtered = opened.reduce_history(&crate::lifecycle_history::LIFECYCLE_HISTORY);
        let after_reduce_us = t_after_reduce.elapsed().as_micros();

        assert_eq!(filtered, unfiltered);
        assert_eq!(filtered.len(), 1);
        eprintln!(
            "BENCH_HISTORY_REDUCE reduce_before_us={before_reduce_us} reduce_after_us={after_reduce_us}"
        );
    }
}

#[cfg(test)]
mod prune_sessions_tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    fn aged(path: &Path, days: u64) {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .expect("open");
        file.set_modified(SystemTime::now() - Duration::from_secs(days * 86_400))
            .expect("mtime");
    }

    fn fixture() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().expect("root");
        let project = root.path().join("--proj--");
        std::fs::create_dir(&project).expect("project");
        (root, project)
    }

    #[test]
    fn prune_sessions_removes_old_and_keeps_recent_and_current() {
        let (root, project) = fixture();
        let (old, recent, current) = (
            project.join("old.jsonl"),
            project.join("recent.jsonl"),
            project.join("cur.jsonl"),
        );
        for path in [&old, &recent, &current] {
            std::fs::write(path, "{}\n").expect("write");
        }
        aged(&old, 40);
        aged(&current, 40);
        aged(&recent, 1);
        let removed = prune_sessions(root.path(), 30, &current, SystemTime::now()).expect("prune");
        assert_eq!(removed, 1);
        assert!(!old.exists() && recent.exists() && current.exists());
    }

    #[test]
    fn new_session_sidecar_is_locked_from_creation_and_survives_first_persist() {
        let dir = tempfile::tempdir().expect("session dir");
        let dir = dir.path().to_string_lossy();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        let file = manager.session_file().expect("session file").to_owned();
        assert!(!Path::new(&file).exists());
        assert!(manager.retention_lock_error().is_none());
        manager.append_message(json!({ "role": "user", "content": "a" }));
        manager.append_message(json!({ "role": "assistant", "content": [] }));
        assert!(Path::new(&file).exists());
        // A separate handle on the sidecar cannot take the lock while the manager lives.
        let probe = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(retention_lock_path(Path::new(&file)))
            .expect("sidecar");
        assert!(probe.try_lock().is_err());
        // The session file itself is never locked, so writers on any platform are unaffected.
        let session = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&file)
            .expect("open");
        assert!(session.try_lock().is_ok());
        drop(session);
        drop(manager);
        assert!(probe.try_lock().is_ok());
    }

    #[test]
    fn prune_sessions_keeps_locked_and_non_jsonl_files() {
        let (root, project) = fixture();
        let (locked, text) = (project.join("locked.jsonl"), project.join("notes.txt"));
        std::fs::write(&locked, "{}\n").expect("write");
        std::fs::write(&text, "x").expect("write");
        aged(&locked, 40);
        aged(&text, 40);
        let holder = open_retention_lock(&locked).expect("sidecar lock");
        #[cfg(unix)]
        let sidecar = retention_lock_path(&locked);
        let removed = prune_sessions(
            root.path(),
            30,
            Path::new("/nonexistent"),
            SystemTime::now(),
        )
        .expect("prune");
        assert_eq!(removed, 0);
        assert!(locked.exists() && text.exists());
        drop(holder);
        let removed = prune_sessions(
            root.path(),
            30,
            Path::new("/nonexistent"),
            SystemTime::now(),
        )
        .expect("prune");
        assert_eq!(removed, 1);
        assert!(!locked.exists() && text.exists());
        #[cfg(unix)]
        assert!(!sidecar.exists(), "sidecar removed with its session");
    }

    #[cfg(unix)]
    #[test]
    fn prune_sessions_collects_only_orphan_sidecars() {
        let (root, project) = fixture();
        let (live, orphan_session) = (project.join("live.jsonl"), project.join("gone.jsonl"));
        std::fs::write(&live, "{}\n").expect("write");
        let live_lock = retention_lock_path(&live);
        std::fs::write(&live_lock, "").expect("sidecar");
        std::fs::write(retention_lock_path(&orphan_session), "").expect("orphan");
        let held = open_retention_lock(&project.join("held.jsonl")).expect("held");
        prune_sessions(
            root.path(),
            30,
            Path::new("/nonexistent"),
            SystemTime::now(),
        )
        .expect("prune");
        assert!(live_lock.exists(), "sidecar of an existing session is kept");
        assert!(!retention_lock_path(&orphan_session).exists());
        assert!(held.path.exists(), "locked sidecar is kept");
    }

    #[cfg(unix)]
    #[test]
    fn lock_on_unlinked_sidecar_is_never_trusted() {
        let (_root, project) = fixture();
        let session = project.join("s.jsonl");
        let path = retention_lock_path(&session);
        let orphan = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .expect("sidecar");
        std::fs::remove_file(&path).expect("unlink");
        let replacement = open_retention_lock(&session).expect("new sidecar");
        // The orphan inode locks fine but is reported as not the path's inode.
        assert!(!lock_verified(&orphan, &path).expect("lock orphan"));
        // Locking the replacement through a second handle is contended, not trusted.
        let again = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .expect("open");
        assert!(lock_verified(&again, &path).is_err());
        drop(replacement);
        // A path that vanished entirely is also a mismatch.
        std::fs::remove_file(&path).expect("unlink");
        assert!(!lock_verified(&again, &path).expect("lock"));
    }

    #[test]
    fn deletion_check_under_lock_skips_freshly_written_files() {
        let (_root, project) = fixture();
        let file = project.join("s.jsonl");
        std::fs::write(&file, "{}\n").expect("write");
        let cutoff = SystemTime::now() - Duration::from_secs(30 * 86_400);
        aged(&file, 40);
        assert!(is_idle_since(&file, cutoff));
        // The session wrote after the initial scan: the mtime is fresh again.
        aged(&file, 1);
        assert!(!is_idle_since(&file, cutoff));
        assert!(!is_idle_since(&project.join("missing.jsonl"), cutoff));
    }

    #[test]
    fn dropping_a_session_leaves_its_sidecar() {
        let dir = tempfile::tempdir().expect("session dir");
        let dir = dir.path().to_string_lossy();
        let manager = SessionManager::create(&dir, Some(&dir), None);
        let sidecar = retention_lock_path(Path::new(manager.session_file().expect("file")));
        assert!(sidecar.exists());
        drop(manager);
        assert!(sidecar.exists());
    }

    #[cfg(unix)]
    #[test]
    fn prune_sessions_does_not_follow_symlinks() {
        let (root, project) = fixture();
        let outside = tempfile::tempdir().expect("outside");
        let target = outside.path().join("victim.jsonl");
        std::fs::write(&target, "{}\n").expect("write");
        aged(&target, 40);
        std::os::unix::fs::symlink(&target, project.join("link.jsonl")).expect("file link");
        std::os::unix::fs::symlink(outside.path(), root.path().join("dirlink")).expect("dir link");
        let removed = prune_sessions(
            root.path(),
            30,
            Path::new("/nonexistent"),
            SystemTime::now(),
        )
        .expect("prune");
        assert_eq!(removed, 0);
        assert!(target.exists());
    }

    #[test]
    fn prune_sessions_invalid_retention_value_is_a_no_op() {
        assert_eq!(parse_retention_days(None), Ok(None));
        assert_eq!(parse_retention_days(Some(30.0)), Ok(Some(30)));
        for bad in [-1.0, 0.0, 1.5, f64::NAN, f64::INFINITY] {
            assert!(parse_retention_days(Some(bad)).is_err(), "{bad}");
        }
    }
}

/// senpi test/suite/regressions/3263-discard-conversation-free-session.test.ts and
/// 3864-lifecycle-only-file-discard.test.ts.
#[cfg(test)]
mod discard_header_only_file_tests {
    use super::*;

    fn started() -> (tempfile::TempDir, SessionManager, String) {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().to_string_lossy().into_owned();
        let manager = SessionManager::create(&path, Some(&path), None);
        let file = manager.session_file().expect("session file").to_owned();
        (dir, manager, file)
    }

    fn exists(file: &str) -> bool {
        Path::new(file).exists()
    }

    #[test]
    fn discards_a_header_only_file_that_extensions_added_startup_bookkeeping_to() {
        let (_dir, mut manager, file) = started();
        manager.persist_header_now().expect("header");
        manager.append_custom_marked("pi-rules.scan", Some(json!({"rules": []})), true);
        manager.append_custom_marked("repository-identity", Some(json!({"root": "/r"})), true);
        assert!(exists(&file));
        assert!(manager.discard_header_only_file());
        assert!(!exists(&file));
        assert!(!manager.is_flushed());
    }

    #[test]
    fn keeps_the_file_once_the_session_has_a_user_message() {
        let (_dir, mut manager, file) = started();
        manager.persist_header_now().expect("header");
        manager.append_custom("pi-rules.scan", Some(json!({"rules": []})));
        manager.append_message(json!({"role": "user", "content": "hi", "timestamp": 1}));
        assert!(!manager.discard_header_only_file());
        assert!(exists(&file));
    }

    #[test]
    fn keeps_the_file_once_the_session_has_an_assistant_message() {
        let (_dir, mut manager, file) = started();
        manager.persist_header_now().expect("header");
        manager.append_message(json!({"role": "assistant", "content": [], "timestamp": 1}));
        assert!(!manager.discard_header_only_file());
        assert!(exists(&file));
    }

    #[test]
    fn keeps_the_file_once_a_delivered_message_reached_the_model_context() {
        let (_dir, mut manager, file) = started();
        manager.persist_header_now().expect("header");
        manager.append_custom_message(
            "session_control_delivery",
            json!("from outside"),
            true,
            Some(json!({"delivery_id": "d1"})),
        );
        assert!(!manager.discard_header_only_file());
        assert!(exists(&file));
    }

    #[test]
    fn keeps_a_shell_command_the_user_ran_before_the_first_prompt() {
        let (_dir, mut manager, file) = started();
        manager.persist_header_now().expect("header");
        manager.append_message(json!({
            "role": "bashExecution", "command": "git status", "output": "clean", "exitCode": 0,
            "cancelled": false, "truncated": false, "timestamp": 1
        }));
        assert!(!manager.discard_header_only_file());
        assert!(exists(&file));
    }

    #[test]
    fn keeps_a_file_whose_custom_entry_was_not_marked_as_startup_bookkeeping() {
        let (_dir, mut manager, file) = started();
        manager.persist_header_now().expect("header");
        manager.append_custom(
            "senpi-memory.session-binding",
            Some(json!({"agent": "test"})),
        );
        assert!(!manager.discard_header_only_file());
        assert!(exists(&file));
    }

    #[test]
    fn persists_the_startup_bookkeeping_mark_on_the_entry() {
        let (dir, mut manager, file) = started();
        manager.persist_header_now().expect("header");
        manager.append_custom_marked("pi-rules.scan", Some(json!({"rules": []})), true);
        manager.append_custom("plain-state", Some(json!({"n": 1})));
        let path = dir.path().to_string_lossy().into_owned();
        let reopened = SessionManager::open(&file, Some(&path), None, None).expect("reopen");
        let marks: Vec<Value> = reopened
            .entries()
            .iter()
            .map(|entry| {
                entry
                    .get("startupBookkeeping")
                    .cloned()
                    .unwrap_or(Value::Null)
            })
            .collect();
        assert_eq!(marks, [json!(true), Value::Null]);
    }

    #[test]
    fn keeps_a_session_the_user_named() {
        let (_dir, mut manager, file) = started();
        manager.persist_header_now().expect("header");
        manager.append_session_info(Some("planning"));
        assert!(!manager.discard_header_only_file());
        assert!(exists(&file));
    }

    #[test]
    fn never_deletes_a_file_it_reopened_from_disk() {
        let (dir, mut manager, file) = started();
        manager.persist_header_now().expect("header");
        manager.append_custom_marked("pi-rules.scan", Some(json!({"rules": []})), true);
        let path = dir.path().to_string_lossy().into_owned();
        let mut reopened = SessionManager::open(&file, Some(&path), None, None).expect("reopen");
        assert!(!reopened.discard_header_only_file());
        assert!(exists(&file));
    }

    #[test]
    fn writes_the_buffered_custom_entries_again_once_a_conversation_starts_after_the_discard() {
        let (dir, mut manager, file) = started();
        manager.persist_header_now().expect("header");
        manager.append_custom_marked("pi-rules.scan", Some(json!({"rules": []})), true);
        assert!(manager.discard_header_only_file());
        manager.append_message(json!({"role": "user", "content": "later", "timestamp": 1}));
        manager.append_message(json!({"role": "assistant", "content": [], "timestamp": 2}));
        assert!(exists(&file));
        let path = dir.path().to_string_lossy().into_owned();
        let reopened = SessionManager::open(&file, Some(&path), None, None).expect("reopen");
        assert_eq!(
            reopened
                .entries()
                .iter()
                .map(|entry| entry_type(entry).to_owned())
                .collect::<Vec<_>>(),
            ["custom", "message", "message"]
        );
    }

    #[test]
    fn discards_a_file_that_only_lifecycle_records_created() {
        for custom_type in ["session-lifecycle", "work-custody", "child-lifecycle"] {
            let (_dir, mut manager, file) = started();
            manager.append_custom(custom_type, Some(json!({"seq": 1})));
            assert!(exists(&file), "{custom_type}");
            assert!(manager.discard_header_only_file(), "{custom_type}");
            assert!(!exists(&file), "{custom_type}");
        }
    }

    #[test]
    fn keeps_a_lifecycle_created_file_once_the_session_has_a_user_message() {
        let (_dir, mut manager, file) = started();
        manager.append_custom("session-lifecycle", Some(json!({"seq": 1})));
        manager.append_message(json!({"role": "user", "content": "hi", "timestamp": 1}));
        assert!(!manager.discard_header_only_file());
        assert!(exists(&file));
    }

    #[test]
    fn range_and_index_reads_match_entries_for_resident_spilled_and_trimmed_sessions() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&dir, Some(&dir), None);
        let big = "Z".repeat(40 * 1024);
        let mut ids = Vec::new();
        for i in 0..40usize {
            let content = if i % 10 == 0 {
                format!("big-{i}-{big}")
            } else {
                format!("msg-{i}")
            };
            let entry = manager.append_message(json!({
                "role": if i % 2 == 0 { "user" } else { "assistant" },
                "content": content,
                "timestamp": i as i64 + 1,
            }));
            ids.push(entry["id"].as_str().expect("id").to_owned());
        }
        manager.resident_store.spill_resident();

        let assert_parity = |m: &SessionManager| {
            let all = m.entries();
            assert_eq!(m.entry_count(), all.len());
            for (idx, entry) in all.iter().enumerate() {
                let id = entry["id"].as_str().expect("id");
                assert_eq!(m.entry_index(id), Some(idx));
                assert_eq!(m.entry_at(idx).as_ref(), Some(entry));
            }
            assert_eq!(m.entry_index("no-such-id"), None);
            assert_eq!(m.entry_at(all.len()), None);
            assert_eq!(m.entries_range(0, all.len()), all);
            assert_eq!(m.entries_range(5, 25), all[5..25].to_vec());
            assert!(m.entries_range(25, 5).is_empty());
            assert!(m.entries_range(all.len(), all.len() + 10).is_empty());

            let mut fwd = Vec::new();
            m.for_each_entry_in_range(3, 18, &mut |entry| {
                fwd.push(entry);
                std::ops::ControlFlow::Continue(())
            });
            assert_eq!(fwd, all[3..18].to_vec());

            let mut rev = Vec::new();
            m.for_each_entry_in_range_rev(3, 18, &mut |entry| {
                rev.push(entry);
                std::ops::ControlFlow::Continue(())
            });
            rev.reverse();
            assert_eq!(rev, all[3..18].to_vec());
        };

        assert_parity(&manager);

        // Compact + trim mirror, then append post-trim tail entries.
        manager.append_compaction("summary", &ids[30], 1000, None, None, None);
        assert!(manager.mirror_trimmed);
        for i in 0..10usize {
            manager.append_message(json!({
                "role": "assistant",
                "content": if i == 5 { format!("post-{big}") } else { format!("post-{i}") },
                "timestamp": 100 + i as i64,
            }));
        }
        manager.resident_store.spill_resident();
        assert_parity(&manager);
    }
}

#[cfg(test)]
mod session_open_shortcut_differential_tests {
    use super::*;
    use crate::compaction::compaction::{estimate_tokens, find_cut_point, find_cut_point_resident};
    use crate::compaction::resume_slice::{
        charge_context_tokens, charge_context_tokens_resident, context_token_parts,
        context_token_parts_resident, plan_resume_slice_resident_with, plan_resume_slice_with,
    };
    use crate::compaction_reply_language::{
        compaction_reply_language_fields, compaction_reply_language_fields_resident,
    };
    use crate::user_language::{
        reply_language_of, reply_language_of_forward, reply_language_of_resident,
    };
    use serde_json::json;

    struct Rng(u64);

    impl Rng {
        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }

        fn gen_range(&mut self, upper: usize) -> usize {
            (self.next_u64() as usize) % upper
        }

        fn gen_bool(&mut self, num: usize, den: usize) -> bool {
            self.gen_range(den) < num
        }
    }

    fn assert_all_shortcuts_match_full(manager: &SessionManager, label: &str) {
        let full_ctx = manager.current_context();
        let full_branch = manager.current_branch();
        let unmat_branch = manager.current_branch_unmaterialized();
        let store = manager.resident_store();

        // 1. has_context_messages_for_switch == !current_context().messages.is_empty()
        assert_eq!(
            manager.has_context_messages_for_switch(),
            !full_ctx.messages.is_empty(),
            "{label}: has_context_messages_for_switch mismatch"
        );

        // 2. current_context_settings == current_context() settings
        let settings = manager.current_context_settings();
        assert_eq!(settings.model, full_ctx.model, "{label}: model mismatch");
        assert_eq!(
            settings.thinking_level, full_ctx.thinking_level,
            "{label}: thinking_level mismatch"
        );
        assert_eq!(
            settings.thinking_selection, full_ctx.thinking_selection,
            "{label}: thinking_selection mismatch"
        );

        // 3. estimate_current_context_tokens == sum(estimate_tokens(current_context().messages))
        let expected_tokens: u64 = full_ctx.messages.iter().map(estimate_tokens).sum();
        assert_eq!(
            manager.estimate_current_context_tokens(),
            expected_tokens,
            "{label}: estimate_current_context_tokens mismatch"
        );

        // 4. Resident token parts, charged tokens, and reply language vs materialized full computation
        let unmat_msgs = manager
            .current_context_messages_unmaterialized()
            .unwrap_or_else(|| full_ctx.messages.clone());
        assert_eq!(
            context_token_parts_resident(&unmat_msgs, store),
            context_token_parts(&full_ctx.messages),
            "{label}: context_token_parts mismatch"
        );
        for scale in [1.0, 1.35, 2.5] {
            assert_eq!(
                charge_context_tokens_resident(&unmat_msgs, scale, store),
                charge_context_tokens(&full_ctx.messages, scale),
                "{label}: charge_context_tokens(scale={scale}) mismatch"
            );
        }

        // 5. Reverse and resident reply language vs legacy forward scan
        let expected_lang = reply_language_of_forward(&full_ctx.messages);
        assert_eq!(
            reply_language_of(&full_ctx.messages),
            expected_lang,
            "{label}: reply_language_of mismatch"
        );
        assert_eq!(
            reply_language_of_resident(&unmat_msgs, store),
            expected_lang,
            "{label}: reply_language_of_resident mismatch"
        );
        assert_eq!(
            compaction_reply_language_fields_resident(&unmat_msgs, store),
            compaction_reply_language_fields(&full_ctx.messages),
            "{label}: compaction_reply_language_fields mismatch"
        );

        // 6. find_cut_point_resident and plan_resume_slice_resident_with vs full computation
        let start = full_branch
            .iter()
            .rposition(|entry| entry_type(entry) == "compaction")
            .map_or(0, |index| {
                full_branch[index]["firstKeptEntryId"]
                    .as_str()
                    .and_then(|id| {
                        full_branch
                            .iter()
                            .position(|entry| entry["id"].as_str() == Some(id))
                    })
                    .unwrap_or(index + 1)
            });
        for keep in [50_i64, 500, 4_000, 20_000] {
            assert_eq!(
                find_cut_point_resident(&unmat_branch, start, unmat_branch.len(), keep, store),
                find_cut_point(&full_branch, start, full_branch.len(), keep),
                "{label}: find_cut_point(keep={keep}) mismatch"
            );
        }

        let token_scale = 1.25_f64;
        for budget in [1_500.0_f64, 5_000.0, 20_000.0] {
            let mut full_clone = full_branch.clone();
            let mut unmat_clone = unmat_branch.clone();
            let expected_plan = plan_resume_slice_with(
                &mut full_clone,
                start,
                budget,
                token_scale,
                |branch, cut| {
                    let id = branch.get(cut)?.get("id")?.as_str()?.to_owned();
                    let preview = json!({
                        "type": "compaction",
                        "id": "__preview__",
                        "parentId": branch.last().and_then(|e| e.get("id")).cloned().unwrap_or(Value::Null),
                        "summary": "checkpoint",
                        "firstKeptEntryId": id,
                        "tokensBefore": expected_tokens,
                        "timestamp": "2026-01-01T00:00:00.000Z",
                    });
                    branch.push(preview);
                    let after = charge_context_tokens(
                        &build_session_context(branch, Some("__preview__")).messages,
                        token_scale,
                    );
                    branch.pop();
                    (after <= budget as u64).then_some((cut, id, after))
                },
            );
            let actual_plan = plan_resume_slice_resident_with(
                &mut unmat_clone,
                start,
                budget,
                token_scale,
                store,
                |branch, cut| {
                    let id = branch.get(cut)?.get("id")?.as_str()?.to_owned();
                    let preview = json!({
                        "type": "compaction",
                        "id": "__preview__",
                        "parentId": branch.last().and_then(|e| e.get("id")).cloned().unwrap_or(Value::Null),
                        "summary": "checkpoint",
                        "firstKeptEntryId": id,
                        "tokensBefore": expected_tokens,
                        "timestamp": "2026-01-01T00:00:00.000Z",
                    });
                    branch.push(preview);
                    let after = charge_context_tokens_resident(
                        &build_session_context(branch, Some("__preview__")).messages,
                        token_scale,
                        store,
                    );
                    branch.pop();
                    (after <= budget as u64).then_some((cut, id, after))
                },
            );
            assert_eq!(
                actual_plan, expected_plan,
                "{label}: plan_resume_slice(budget={budget}) mismatch"
            );
        }
    }

    fn random_user_content(rng: &mut Rng, turn: usize) -> Value {
        let pad_en = "Detailed engineering discussion without directives. ".repeat(30);
        let pad_ko = "이것은 세션 재개 테스트를 위한 긴 한국어 문장입니다. ".repeat(24);
        let img = "QUFBQUFBQUFBQUFB".repeat(120);
        match rng.gen_range(9) {
            0 => json!(format!("Turn {turn}: {pad_en}")),
            1 => json!(format!("Turn {turn}: {pad_ko}")),
            2 => json!("Please reply in Japanese"),
            3 => json!(format!(
                "{}Please reply in Korean{}",
                " ".repeat(1100),
                " ".repeat(100)
            )),
            4 => json!("Reply language: Korean (explicitly requested by the user)."),
            5 => json!("Reply language: Japanese (the language of the user's messages)."),
            6 => json!(format!(
                "```txt\nPlease reply in French\n```\nTurn {turn}: {pad_en}"
            )),
            7 => json!([
                {"type": "text", "text": format!("Inspect image {turn}: {pad_en}")},
                {"type": "image", "mimeType": "image/png", "data": img}
            ]),
            _ => json!([
                {"type": "image", "mimeType": "image/png", "data": img},
                {"type": "text", "text": "Please reply in Spanish"}
            ]),
        }
    }

    fn append_random_step(
        manager: &mut SessionManager,
        rng: &mut Rng,
        known_ids: &mut Vec<String>,
        step: usize,
    ) {
        let big = "assistant payload text for resident blob spill and packing ".repeat(28);
        match rng.gen_range(12) {
            0..=2 => {
                let entry = manager.append_message(json!({
                    "role": "user",
                    "content": random_user_content(rng, step),
                    "timestamp": step as i64 * 10,
                }));
                if let Some(id) = entry["id"].as_str() {
                    known_ids.push(id.to_owned());
                }
            }
            3..=5 => {
                let failed = rng.gen_bool(1, 4);
                let call_id = format!("call_{step}");
                let mut blocks = vec![json!({
                    "type": "text",
                    "text": format!("reply {step}: {big}"),
                })];
                if rng.gen_bool(1, 2) {
                    blocks.push(json!({
                        "type": "thinking",
                        "thinking": format!("thought {step}: {big}"),
                    }));
                }
                let has_call = rng.gen_bool(1, 2);
                if has_call {
                    blocks.push(json!({
                        "type": "toolCall",
                        "id": call_id,
                        "name": "read_file",
                        "arguments": {"path": format!("file_{step}.rs"), "note": big},
                    }));
                }
                let entry = manager.append_message(json!({
                    "role": "assistant",
                    "content": blocks,
                    "stopReason": if failed { "error" } else { "stop" },
                    "usage": {
                        "input": 100 + step,
                        "output": 40,
                        "cacheRead": 10,
                        "cacheWrite": 5,
                        "cost": {"total": 0.005}
                    },
                    "timestamp": step as i64 * 10 + 1,
                }));
                if let Some(id) = entry["id"].as_str() {
                    known_ids.push(id.to_owned());
                }
                if has_call {
                    let tr_content = if rng.gen_bool(1, 3) {
                        json!([
                            {"type": "text", "text": format!("tool output {step}: {big}")},
                            {"type": "image", "mimeType": "image/png", "data": "QkJCQkJCQkJC".repeat(120)}
                        ])
                    } else {
                        json!([{"type": "text", "text": format!("tool output {step}: {big}")}])
                    };
                    let tr = manager.append_message(json!({
                        "role": "toolResult",
                        "toolCallId": format!("call_{step}"),
                        "toolName": "read_file",
                        "content": tr_content,
                        "isError": false,
                        "timestamp": step as i64 * 10 + 2,
                    }));
                    if let Some(id) = tr["id"].as_str() {
                        known_ids.push(id.to_owned());
                    }
                }
            }
            6 => {
                let entry = manager.append_message(json!({
                    "role": "bashExecution",
                    "command": format!("echo step-{step}"),
                    "output": format!("stdout {step}: {big}"),
                    "exitCode": 0,
                    "timestamp": step as i64 * 10 + 3,
                }));
                if let Some(id) = entry["id"].as_str() {
                    known_ids.push(id.to_owned());
                }
            }
            7 => {
                manager.append_custom(
                    "test-custom-entry",
                    Some(json!({"step": step, "blob": big})),
                );
                if rng.gen_bool(1, 2) {
                    manager.append_custom_message(
                        "test-custom-msg",
                        json!(format!("custom msg {step}: {big}")),
                        true,
                        None,
                    );
                }
            }
            8 => {
                manager.append_session_info(Some(&format!("renamed-session-{step}")));
                if rng.gen_bool(1, 2) {
                    manager.append_model_change("openai", "gpt-4o-mini", None, None);
                    manager.append_thinking_level_change("medium", None);
                }
            }
            9 => {
                if !known_ids.is_empty() {
                    let target = known_ids[rng.gen_range(known_ids.len())].clone();
                    let _ = manager.set_leaf(Some(&target));
                    if rng.gen_bool(1, 2) {
                        manager.append_branch_summary(
                            &target,
                            &format!("branch summary {step}: {big}"),
                            None,
                            Some(json!({"input": 25, "output": 10})),
                            None,
                        );
                    }
                }
            }
            10 => {
                let branch = manager.current_branch();
                if branch.len() >= 4 {
                    let keep_idx = branch.len() - 2;
                    if let Some(kept_id) = branch[keep_idx]["id"].as_str() {
                        let kept_id = kept_id.to_owned();
                        let reply_lang =
                            compaction_reply_language_fields(&manager.current_context().messages);
                        manager.append_compaction_with_reply_language(
                            &format!("compaction summary {step}: {big}"),
                            &kept_id,
                            1_000,
                            None,
                            Some(json!({"input": 50, "output": 20})),
                            None,
                            reply_lang,
                        );
                    }
                }
            }
            _ => {
                if rng.gen_bool(1, 3) {
                    manager.reset_leaf();
                }
            }
        }
    }

    #[test]
    fn differential_seeded_random_sessions_match_full_computation() {
        for seed in 1_u64..=24 {
            let mut rng = Rng(seed * 0x1000_0000_01b3);
            let dir = tempfile::tempdir().expect("tempdir");
            let directory = dir.path().to_string_lossy().into_owned();
            let mut manager = SessionManager::create(&directory, Some(&directory), None);
            let mut known_ids = Vec::new();

            for step in 0..24 {
                append_random_step(&mut manager, &mut rng, &mut known_ids, step);
            }
            manager.resident_store().spill_resident();
            assert_all_shortcuts_match_full(&manager, &format!("seed={seed}/live"));

            // Reopen from disk (triggers externalize + pack_entry on non-user messages)
            if let Some(file) = manager.session_file().map(str::to_owned) {
                let mut reopened =
                    SessionManager::open(&file, Some(&directory), None, None).expect("reopen");
                reopened.resident_store().spill_resident();
                assert_all_shortcuts_match_full(&reopened, &format!("seed={seed}/reopened"));

                // Mutate entries after load (append, branch, rename, compact)
                for step in 24..30 {
                    append_random_step(&mut reopened, &mut rng, &mut known_ids, step);
                }
                reopened.resident_store().spill_resident();
                assert_all_shortcuts_match_full(&reopened, &format!("seed={seed}/mutated"));

                // Fork from an interior node when available
                let branch = reopened.current_branch();
                if let Some(fork_id) = branch
                    .get(branch.len() / 2)
                    .and_then(|e| e["id"].as_str())
                    .map(str::to_owned)
                    && let Ok(Some(fork_file)) = reopened.create_branched_session(&fork_id)
                {
                    let forked = SessionManager::open(&fork_file, Some(&directory), None, None)
                        .expect("open fork");
                    forked.resident_store().spill_resident();
                    assert_all_shortcuts_match_full(&forked, &format!("seed={seed}/forked"));
                }

                // Reset via new_session and verify empty + post-reset parity
                reopened.new_session(None);
                assert_all_shortcuts_match_full(&reopened, &format!("seed={seed}/reset_empty"));
                reopened.append_message(json!({
                    "role": "user",
                    "content": "post-reset message",
                    "timestamp": 999,
                }));
                assert_all_shortcuts_match_full(&reopened, &format!("seed={seed}/post_reset"));
            }
        }
    }

    #[test]
    fn differential_torn_v1_v2_and_packed_sessions_match_full_computation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let directory = dir.path().to_string_lossy().into_owned();
        let big = "payload text for resident store spill ".repeat(40);

        // 1. Torn file (truncated trailing JSON line)
        let torn = dir.path().join("torn.jsonl");
        std::fs::write(
            &torn,
            format!(
                "{}\n{}\n{}\n{{\"type\":\"message\",\"id\":\"m3\",\"message\":{{\"role\":\"user\",\"content\":\"trunc",
                json!({"type": "session", "version": 3, "id": "torn-1", "timestamp": "2026-01-01T00:00:00.000Z", "cwd": "."}),
                json!({"type": "message", "id": "m1", "parentId": null, "timestamp": "2026-01-01T00:00:01.000Z", "message": {"role": "user", "content": format!("u1 {big}"), "timestamp": 1}}),
                json!({"type": "message", "id": "m2", "parentId": "m1", "timestamp": "2026-01-01T00:00:02.000Z", "message": {"role": "assistant", "content": [{"type": "text", "text": format!("a1 {big}")}], "timestamp": 2}}),
            ),
        )
        .expect("write torn");
        let torn_mgr = SessionManager::open(&torn.to_string_lossy(), Some(&directory), None, None)
            .expect("open torn");
        torn_mgr.resident_store().spill_resident();
        assert_all_shortcuts_match_full(&torn_mgr, "torn");

        // 2. v1 file (no id/parentId, migrated on open)
        let v1 = dir.path().join("v1.jsonl");
        std::fs::write(
            &v1,
            format!(
                "{}\n{}\n{}\n",
                json!({"type": "session", "id": "v1-1", "timestamp": "2026-01-01T00:00:00.000Z", "cwd": "."}),
                json!({"type": "message", "timestamp": "2026-01-01T00:00:01.000Z", "message": {"role": "user", "content": format!("Please reply in Korean"), "timestamp": 1}}),
                json!({"type": "message", "timestamp": "2026-01-01T00:00:02.000Z", "message": {"role": "assistant", "content": [{"type": "text", "text": format!("a1 {big}")}], "timestamp": 2}}),
            ),
        )
        .expect("write v1");
        let v1_mgr = SessionManager::open(&v1.to_string_lossy(), Some(&directory), None, None)
            .expect("open v1");
        v1_mgr.resident_store().spill_resident();
        assert_all_shortcuts_match_full(&v1_mgr, "v1");

        // 3. v2 file (compaction with firstKeptEntryIndex, migrated to v3 on open)
        let v2 = dir.path().join("v2.jsonl");
        std::fs::write(
            &v2,
            format!(
                "{}\n{}\n{}\n{}\n",
                json!({"type": "session", "version": 2, "id": "v2-1", "timestamp": "2026-01-01T00:00:00.000Z", "cwd": "."}),
                json!({"type": "message", "id": "a1", "parentId": null, "timestamp": "2026-01-01T00:00:01.000Z", "message": {"role": "user", "content": format!("u1 {big}"), "timestamp": 1}}),
                json!({"type": "message", "id": "a2", "parentId": "a1", "timestamp": "2026-01-01T00:00:02.000Z", "message": {"role": "assistant", "content": [{"type": "text", "text": format!("r1 {big}")}], "timestamp": 2}}),
                json!({"type": "compaction", "id": "c1", "parentId": "a2", "timestamp": "2026-01-01T00:00:03.000Z", "summary": "v2 summary", "firstKeptEntryIndex": 2, "tokensBefore": 500}),
            ),
        )
        .expect("write v2");
        let v2_mgr = SessionManager::open(&v2.to_string_lossy(), Some(&directory), None, None)
            .expect("open v2");
        v2_mgr.resident_store().spill_resident();
        assert_all_shortcuts_match_full(&v2_mgr, "v2");
    }

    #[test]
    fn benchmark_resume_shortcuts_before_vs_after() {
        let dir = tempfile::tempdir().expect("tempdir");
        let directory = dir.path().to_string_lossy().into_owned();
        let mut manager = SessionManager::create(&directory, Some(&directory), None);
        let body = "benchmark message payload for resident metadata estimation ".repeat(120);
        for i in 0..80 {
            manager.append_message(json!({
                "role": "user",
                "content": format!("u-{i}: {body}"),
                "timestamp": i * 2,
            }));
            manager.append_message(json!({
                "role": "assistant",
                "content": [{"type": "text", "text": format!("a-{i}: {body}")}],
                "timestamp": i * 2 + 1,
            }));
        }
        let file = manager.session_file().expect("file").to_owned();
        let reopened = SessionManager::open(&file, Some(&directory), None, None).expect("open");
        reopened.resident_store().spill_resident();

        // Before: full current_context() + estimate_tokens + full current_branch() + find_cut_point
        let t0 = std::time::Instant::now();
        let full_ctx = reopened.current_context();
        let before_tokens: u64 = full_ctx.messages.iter().map(estimate_tokens).sum();
        let full_branch = reopened.current_branch();
        let before_cut = find_cut_point(&full_branch, 0, full_branch.len(), 20_000);
        let before_us = t0.elapsed().as_micros();

        // After: resident metadata estimate_current_context_tokens + find_cut_point_resident
        let t1 = std::time::Instant::now();
        let after_tokens = reopened.estimate_current_context_tokens();
        let unmat_branch = reopened.current_branch_unmaterialized();
        let after_cut = find_cut_point_resident(
            &unmat_branch,
            0,
            unmat_branch.len(),
            20_000,
            reopened.resident_store(),
        );
        let after_us = t1.elapsed().as_micros();

        assert_eq!(before_tokens, after_tokens);
        assert_eq!(before_cut, after_cut);
        assert!(
            after_us <= before_us + 50_000,
            "before={before_us}us after={after_us}us"
        );
    }
}
