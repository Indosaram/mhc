//! The mid-task memory advisor: a small helper model watches the session's recent activity and,
//! when one of the identity's stored notes bears on the work in progress, hands the agent a hidden
//! one-sentence hint that points at the note.
//!
//! Behaviour spec: `docs/cleanroom/specs/memory-surface.md` §6. Holding and delivery are
//! [`crate::kibitzer`]; hint admission is [`crate::recall_gate`]; ranking is [`crate::select`] and
//! [`crate::recall_planner`]; touched projects are [`crate::project_scope`]. This module owns the
//! event feed, the decision to wake the helper, the helper's tool loop, and the messages and
//! entries the extension sends.
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use maho_ext_api::{CustomMessage, Model, ModelRegistry, ToolContent};
use serde_json::{Value, json};

use crate::bm25::{QueryExpansions, RecallDocument};
use crate::engine::{EngineConfig, MemoryStore};
use crate::engine_recall::RecallInput;
use crate::kibitzer::{DeliveryOutcome, DeliveryVia, Kibitzer, Nudge, ToolResultGate};
use crate::ledger::{SessionLedger, Surfaced, content_hash};
use crate::project_scope::{ProjectScope, Touched};
use crate::select::{RecallCandidate, SelectOptions, select_candidates};

/// The helper's hint tool (an interface fact).
pub const NUDGE_TOOL: &str = "nudge";
/// The helper's read-only note tool.
pub const MEMORY_TOOL: &str = "memory";
/// The helper's view of the main session.
pub const ACTIVITY_TOOL: &str = "recent_activity";
/// Longest hint, in characters.
pub const HINT_MAX_CHARS: usize = 180;
/// Wall time of one wake.
pub const WAKE_TIMEOUT: Duration = Duration::from_secs(120);

const EVENT_WINDOW: usize = 16;
/// Candidates per wake, unless `memory.recall.max_items` allows more nudges than this.
const MIN_CANDIDATES: usize = 2;
/// The newest session entries searched for note paths the agent has already seen.
const MENTION_ENTRIES: usize = 200;
const READ_CAP: usize = 4000;
const ACTIVITY_MAX: usize = 30;
const SEARCH_HITS: usize = 8;
const MAX_EXPANSION_TERMS: usize = 4;
const TOOL_RESULTS_PER_EXTRA_WAKE: u64 = 5;
const FAILURES_BEFORE_BACKOFF: u32 = 4;
const BACKOFF_START: Duration = Duration::from_secs(2);
const BACKOFF_CAP: Duration = Duration::from_secs(600);
/// At most this many wakes that delivered a nudge per session inside [`NUDGE_COOLDOWN_WINDOW`].
const NUDGE_COOLDOWN_LIMIT: usize = 2;
const NUDGE_COOLDOWN_WINDOW: Duration = Duration::from_secs(600);
const HIDDEN_TYPES: [&str; 2] = ["memory-recall", "memory-binding"];

/// `memory.recall.event_caps`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EventCaps {
    pub prompt: usize,
    pub tool_args: usize,
    pub result_head: usize,
    pub assistant: usize,
}

/// The advisor's settings for one identity (`memory.recall.*`, `memory.project_scope.*`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub enabled: bool,
    pub category: String,
    pub max_items: usize,
    pub tool_budget: usize,
    pub max_concurrent_wakes: u64,
    pub sidecar_max_tokens: usize,
    pub query_expansion: bool,
    pub caps: EventCaps,
    pub project_nudge: bool,
    pub project_recall: bool,
}

fn size(config: &EngineConfig, pointer: &str, default: u64) -> usize {
    usize::try_from(config.number(pointer, default)).unwrap_or(usize::MAX)
}

impl Settings {
    pub fn from_config(config: &EngineConfig) -> Self {
        Self {
            enabled: config.flag("/recall/enabled", true),
            category: config
                .text("/recall/category")
                .unwrap_or_else(|| "quick".to_owned()),
            max_items: size(
                config,
                "/recall/max_items",
                crate::engine_recall::DEFAULT_MAX_ITEMS,
            )
            .max(1),
            tool_budget: size(config, "/recall/tool_budget", 8).max(1),
            max_concurrent_wakes: config.number("/recall/max_concurrent_wakes", 2).max(1),
            sidecar_max_tokens: size(config, "/recall/sidecar_max_tokens", 48_000).max(1),
            query_expansion: config.flag("/recall/query_expansion", false),
            caps: EventCaps {
                prompt: size(config, "/recall/event_caps/prompt", 4000),
                tool_args: size(config, "/recall/event_caps/tool_args", 400),
                result_head: size(config, "/recall/event_caps/result_head", 600),
                assistant: size(config, "/recall/event_caps/assistant", 1500),
            },
            project_nudge: config.flag("/project_scope/nudge", true),
            project_recall: config.flag("/project_scope/recall", true),
        }
    }
}

/// One thing the main session did, as the helper reads it.
#[derive(Clone, Copy, Debug)]
pub enum FeedEvent<'a> {
    Prompt(&'a str),
    ToolCall { name: &'a str, args: &'a Value },
    ToolResult { name: &'a str, output: &'a str },
    Assistant(&'a str),
}

fn head(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

/// The event's body: redacted, then cut to its cap.
pub fn event_body(event: FeedEvent<'_>, caps: EventCaps) -> String {
    let (raw, limit) = match event {
        FeedEvent::Prompt(text) => (text.to_owned(), caps.prompt),
        FeedEvent::ToolCall { args, .. } => (args.to_string(), caps.tool_args),
        FeedEvent::ToolResult { output, .. } => (output.to_owned(), caps.result_head),
        FeedEvent::Assistant(text) => (text.to_owned(), caps.assistant),
    };
    head(&crate::redact::redact_secret_like_material(&raw), limit)
}

/// The event as one compact line of the feed.
pub fn event_line(event: FeedEvent<'_>, caps: EventCaps) -> String {
    let body = event_body(event, caps).replace('\n', " ");
    match event {
        FeedEvent::Prompt(_) => format!("[prompt] {body}"),
        FeedEvent::ToolCall { name, .. } => format!("[tool_call {name}] {body}"),
        FeedEvent::ToolResult { name, .. } => format!("[tool_result {name}] {body}"),
        FeedEvent::Assistant(_) => format!("[assistant] {body}"),
    }
}

/// The newest events verbatim; older ones folded into a count.
#[derive(Debug, Default)]
pub struct Feed {
    events: VecDeque<String>,
    folded: usize,
    fresh: bool,
}

impl Feed {
    pub fn push(&mut self, line: String) {
        self.events.push_back(line);
        while self.events.len() > EVENT_WINDOW {
            self.events.pop_front();
            self.folded += 1;
        }
        self.fresh = true;
    }

    pub fn has_fresh(&self) -> bool {
        self.fresh
    }

    pub fn render(&self) -> String {
        let mut out = Vec::new();
        if self.folded > 0 {
            out.push(format!("({} earlier events folded)", self.folded));
        }
        out.extend(self.events.iter().cloned());
        out.join("\n")
    }

    fn consume(&mut self) {
        self.fresh = false;
    }
}

/// A note the helper may search, read and point at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Note {
    /// The path, qualified as `@<identity>/<path>` for another project's note.
    pub key: String,
    pub description: String,
    pub body: String,
}

/// The committed, non-`system/` notes of a store; `qualify` names another project's identity.
pub fn notes_of(store: &MemoryStore, qualify: Option<&str>) -> Vec<Note> {
    store
        .committed_files()
        .unwrap_or_default()
        .into_iter()
        .filter(|file| !file.path.starts_with("system/"))
        .filter_map(|file| {
            let content = file.content?;
            let block = crate::agreements::Block::parse(file.path.clone(), &content);
            Some(Note {
                key: match qualify {
                    Some(identity) => format!("@{identity}/{}", file.path),
                    None => file.path,
                },
                description: block.description.unwrap_or_default(),
                body: block.body,
            })
        })
        .collect()
}

/// [`notes_of`] without the notes that restate a line the store's owner asked memory to forget
/// (`session-policy.md` §10.6). A store whose suppressions cannot be read offers no note: the
/// advisor must not point at what it cannot filter.
fn unsuppressed_notes(store: &MemoryStore, qualify: Option<&str>) -> Vec<Note> {
    let suppressions = match crate::owner_requests::Suppressions::load(store) {
        Ok(suppressions) => suppressions,
        Err(error) => {
            crate::engine::warn(&format!(
                "memory advisor: hints withheld, the owner suppressions cannot be read: {error}"
            ));
            return Vec::new();
        }
    };
    let mut notes = notes_of(store, qualify);
    notes.retain(|note| {
        !suppressions.withholds(&note.description) && !suppressions.withholds(&note.body)
    });
    notes
}

fn documents(notes: &[Note]) -> Vec<RecallDocument> {
    notes
        .iter()
        .map(|note| RecallDocument {
            path: note.key.clone(),
            description: note.description.clone(),
            body: note.body.clone(),
        })
        .collect()
}

fn ledger_path(store: &MemoryStore, session: &str) -> PathBuf {
    store.paths.recall_ledger.join(format!(
        "{}.json",
        crate::ledger::sanitize_session_filename(session)
    ))
}

fn read_ledger(store: &MemoryStore, session: &str) -> SessionLedger {
    std::fs::read_to_string(ledger_path(store, session))
        .map(|text| SessionLedger::parse(&text))
        .unwrap_or_default()
}

/// The notes the session's recall ledger already shows with their current content.
fn ledger_surfaced(store: &MemoryStore, session: &str, notes: &[Note]) -> BTreeSet<String> {
    let ledger = read_ledger(store, session);
    notes
        .iter()
        .filter(|note| ledger.is_current(&note.key, &content_hash(&note.body)))
        .map(|note| note.key.clone())
        .collect()
}

/// Record accepted nudges in the session's recall ledger, so the per-turn recall does not show
/// the same notes again. Another project's notes are not tracked there.
fn record_surfaced(store: &MemoryStore, session: &str, notes: &[Note], nudges: &[Nudge]) {
    let entries: Vec<Surfaced> = nudges
        .iter()
        .filter_map(|nudge| {
            notes
                .iter()
                .find(|note| note.key == nudge.path && !note.key.starts_with('@'))
                .map(|note| Surfaced {
                    path: note.key.clone(),
                    hash: content_hash(&note.body),
                })
        })
        .collect();
    if entries.is_empty() {
        return;
    }
    let mut ledger = read_ledger(store, session);
    ledger.mark_surfaced(&entries, &crate::engine::now_iso());
    let written =
        crate::engine::write_atomic(&ledger_path(store, session), ledger.render().as_bytes());
    if let Err(error) = written {
        crate::engine::warn(&format!("memory advisor ledger: {error}"));
    }
}

fn ranked(
    notes: &[Note],
    queries: &[String],
    expansions: Option<QueryExpansions>,
    surfaced: &BTreeSet<String>,
    max: usize,
) -> Vec<RecallCandidate> {
    select_candidates(
        &documents(notes),
        queries,
        &SelectOptions {
            max_items: max,
            surfaced: surfaced.clone(),
            expansions,
            ..SelectOptions::default()
        },
    )
}

/// The deterministic top candidates for what the user asked and the agent touched, skipping paths
/// already surfaced.
pub fn candidates(
    notes: &[Note],
    input: &RecallInput,
    surfaced: &BTreeSet<String>,
    max: usize,
) -> Vec<RecallCandidate> {
    let queries =
        crate::recall_planner::plan_recall_queries(&input.user_texts, Some(&input.tool_texts));
    if queries.is_empty() {
        return Vec::new();
    }
    ranked(notes, &queries, None, surfaced, max)
}

/// The notes whose path occurs in `entries`: the agent has already read, searched up or been shown
/// them.
fn mentioned(notes: &[Note], entries: &[Value]) -> BTreeSet<String> {
    let keys: HashSet<&str> = notes.iter().map(|note| note.key.as_str()).collect();
    let mut found = BTreeSet::new();
    for entry in entries {
        find_mentions(entry, &keys, &mut found);
    }
    found
}

fn find_mentions(value: &Value, keys: &HashSet<&str>, found: &mut BTreeSet<String>) {
    match value {
        Value::String(text) => find_paths(text, keys, found),
        Value::Array(items) => {
            for item in items {
                find_mentions(item, keys, found);
            }
        }
        Value::Object(fields) => {
            for field in fields.values() {
                find_mentions(field, keys, found);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// One pass over `text`: every `.md` that ends a path is looked up with each of its `/` suffixes,
/// so an absolute path into the memory repository counts as a mention of the note.
fn find_paths(text: &str, keys: &HashSet<&str>, found: &mut BTreeSet<String>) {
    let ends_path = |ch: char| ch.is_whitespace() || "\"'`])}>:;,!?\\".contains(ch);
    let before_path = |ch: char| ch.is_whitespace() || "\"'`([{<:;,=|\\".contains(ch);
    for (at, extension) in text.match_indices(".md") {
        let end = at + extension.len();
        if !text[end..].chars().next().is_none_or(ends_path) {
            continue;
        }
        let stem = text[..at].rsplit(before_path).next().unwrap_or_default();
        let path = &text[at - stem.len()..end];
        let starts = std::iter::once(0).chain(path.match_indices('/').map(|(slash, _)| slash + 1));
        for start in starts {
            if let Some(key) = keys.get(&path[start..]) {
                found.insert((*key).to_owned());
            }
        }
    }
}

/// One tool call the helper made.
#[derive(Clone, Debug, PartialEq)]
pub struct HelperCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

/// One turn of the helper's conversation.
#[derive(Clone, Debug)]
pub enum HelperMessage {
    User(String),
    Assistant {
        text: String,
        calls: Vec<HelperCall>,
        /// The provider's message, replayed verbatim on the next request.
        raw: Option<Arc<maho_ai::types::AssistantMessage>>,
    },
    ToolResult {
        call_id: String,
        name: String,
        text: String,
        is_error: bool,
    },
}

impl HelperMessage {
    fn chars(&self) -> usize {
        match self {
            Self::User(text) => text.len(),
            Self::Assistant { text, calls, .. } => {
                text.len()
                    + calls
                        .iter()
                        .map(|call| call.name.len() + call.arguments.to_string().len())
                        .sum::<usize>()
            }
            Self::ToolResult { text, .. } => text.len(),
        }
    }
}

/// What the helper answered with.
#[derive(Clone, Debug, Default)]
pub struct HelperReply {
    pub text: String,
    pub calls: Vec<HelperCall>,
    pub raw: Option<Arc<maho_ai::types::AssistantMessage>>,
}

pub type HelperFuture = Pin<Box<dyn Future<Output = Result<HelperReply, String>> + Send>>;

/// A tool-using model turn; the advisor's only view of a provider.
pub trait HelperModel: Send + Sync {
    fn respond(
        &self,
        system: String,
        conversation: Vec<HelperMessage>,
        tools: Vec<maho_ai::types::Tool>,
    ) -> HelperFuture;

    /// `provider/id`, for the failure entry.
    fn label(&self) -> String;
}

/// The helper's conversation for one main session, kept across wakes.
#[derive(Clone, Debug, Default)]
pub struct Conversation {
    pub messages: Vec<HelperMessage>,
}

impl Conversation {
    /// Estimated size in tokens (bytes / 4).
    pub fn estimated_tokens(&self) -> usize {
        self.messages
            .iter()
            .map(HelperMessage::chars)
            .sum::<usize>()
            / 4
    }
}

const HELPER_INSTRUCTIONS: &str = "You sit beside a coding agent while it works and look after the \
person's stored memory notes. You never speak to the agent. The one thing that can reach it is a \
`nudge` call: it shows the agent a single note path with a one-sentence hint.\n\n\
Each update lists candidate notes, with an excerpt of each, and the agent's latest activity. You \
may look closer with the `memory` tool (search or read notes) and the `recent_activity` tool \
(recent entries of the main session). Then decide:\n\
- Silence is the normal result. Being about the same topic, tool or project is no reason to \
speak, and neither is having candidates listed. Stop without calling `nudge`.\n\
- Call `nudge` only when knowing the note would make the agent act differently in its very next \
steps: the note shows that the current approach already failed, names a limit the agent is about \
to break, or holds an answer the agent is about to work out again. Give that note's path and one \
short factual sentence with the fact that matters. Only a candidate listed in the current update \
can be nudged; other notes you find are background for your decision.\n\
- If the only thing to say is that a note is about something else, say nothing.\n\n\
A hint reports the note; it does not tell the agent what to do, does not judge the note, and \
does not repeat what the agent already has in front of it. Never put passwords, keys or tokens in \
a hint.";

fn tool(name: &str, description: &str, parameters: Value) -> maho_ai::types::Tool {
    maho_ai::types::Tool {
        name: name.to_owned(),
        description: description.to_owned(),
        parameters,
        output_schema: None,
        freeform: None,
        constrained_sampling: None,
    }
}

/// The tools offered to the helper (never to the main agent).
pub fn helper_tools(query_expansion: bool) -> Vec<maho_ai::types::Tool> {
    let mut memory = json!({
        "type": "object",
        "properties": {
            "operation": {"type": "string", "enum": ["search", "read"]},
            "query": {"type": "string", "description": "words to search the notes for (search)"},
            "path": {"type": "string", "description": "the note to read (read)"}
        },
        "required": ["operation"]
    });
    if query_expansion {
        memory["properties"]["expand"] = json!({
            "type": "array",
            "items": {"type": "string"},
            "maxItems": MAX_EXPANSION_TERMS,
            "description": "up to four extra terms that widen the search"
        });
    }
    vec![
        tool(
            MEMORY_TOOL,
            "Search the stored notes, or read one note's text.",
            memory,
        ),
        tool(
            ACTIVITY_TOOL,
            "Read the newest entries of the main session as text.",
            json!({"type": "object", "properties": {
                "count": {"type": "integer", "minimum": 1, "maximum": ACTIVITY_MAX}
            }}),
        ),
        tool(
            NUDGE_TOOL,
            "Point the agent at one stored note with a one-sentence factual hint.",
            json!({"type": "object", "properties": {
                "path": {"type": "string"},
                "hint": {"type": "string", "maxLength": HINT_MAX_CHARS}
            }, "required": ["path", "hint"]}),
        ),
    ]
}

/// Why a hint is refused, or `None` when it may be delivered.
pub fn hint_problem(hint: &str) -> Option<String> {
    let hint = hint.trim();
    if hint.chars().count() > HINT_MAX_CHARS {
        return Some(format!(
            "the hint is longer than {HINT_MAX_CHARS} characters"
        ));
    }
    if crate::redact::contains_secret_like_material(hint) {
        return Some("the hint contains secret-like material".to_owned());
    }
    crate::recall_gate::describe_invalid_hint(hint)
        .map(|reason| format!("the hint is not a plain fact about the note ({reason:?})"))
}

/// The inputs of one wake.
pub struct Wake<'a> {
    pub settings: &'a Settings,
    /// Every note the helper may search or read.
    pub notes: &'a [Note],
    /// The only notes a nudge may point at.
    pub candidates: &'a [RecallCandidate],
    pub events: String,
    pub activity: &'a [String],
    pub surfaced: &'a BTreeSet<String>,
}

/// The nudges a wake accepted, and how many tool calls it made.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WakeOutcome {
    pub nudges: Vec<Nudge>,
    pub tool_calls: usize,
}

fn listing(notes: &[RecallCandidate]) -> String {
    let lines: Vec<String> = notes
        .iter()
        .map(|note| {
            format!(
                "- {} — {}\n  excerpt: {}",
                note.path, note.description, note.excerpt
            )
        })
        .collect();
    lines.join("\n")
}

fn update_text(wake: &Wake<'_>) -> String {
    format!(
        "Candidate notes:\n{}\n\nLatest activity:\n{}",
        listing(wake.candidates),
        wake.events
    )
}

/// Run the helper once: seed or continue its conversation, answer its tool calls within the
/// budget, and collect the nudges it is allowed to make.
pub async fn run_wake(
    model: &dyn HelperModel,
    conversation: &mut Conversation,
    wake: Wake<'_>,
) -> Result<WakeOutcome, String> {
    if conversation.estimated_tokens() > wake.settings.sidecar_max_tokens {
        conversation.messages.clear();
    }
    conversation
        .messages
        .push(HelperMessage::User(update_text(&wake)));
    let tools = helper_tools(wake.settings.query_expansion);
    let mut outcome = WakeOutcome::default();
    loop {
        let reply = model
            .respond(
                HELPER_INSTRUCTIONS.to_owned(),
                conversation.messages.clone(),
                tools.clone(),
            )
            .await?;
        let calls = reply.calls.clone();
        conversation.messages.push(HelperMessage::Assistant {
            text: reply.text,
            calls: reply.calls,
            raw: reply.raw,
        });
        if calls.is_empty() {
            return Ok(outcome);
        }
        let mut ended = false;
        for call in calls {
            let (text, is_error) = if ended {
                (
                    "The wake has ended; this call was not run.".to_owned(),
                    true,
                )
            } else if outcome.tool_calls >= wake.settings.tool_budget {
                ended = true;
                (
                    format!(
                        "The tool budget of {} calls for this wake is used up.",
                        wake.settings.tool_budget
                    ),
                    true,
                )
            } else {
                outcome.tool_calls += 1;
                let result = answer(&call, &wake, &mut outcome);
                if outcome.nudges.len() >= wake.settings.max_items {
                    ended = true;
                }
                result
            };
            conversation.messages.push(HelperMessage::ToolResult {
                call_id: call.id,
                name: call.name,
                text,
                is_error,
            });
        }
        if ended {
            return Ok(outcome);
        }
    }
}

fn text_arg<'a>(call: &'a HelperCall, key: &str) -> Option<&'a str> {
    call.arguments
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn answer(call: &HelperCall, wake: &Wake<'_>, outcome: &mut WakeOutcome) -> (String, bool) {
    match call.name.as_str() {
        MEMORY_TOOL => match text_arg(call, "operation") {
            Some("search") => {
                let Some(query) = text_arg(call, "query") else {
                    return ("search needs a query".to_owned(), true);
                };
                let queries = vec![query.to_owned()];
                let expansions = wake
                    .settings
                    .query_expansion
                    .then(|| call.arguments.get("expand").and_then(Value::as_array))
                    .flatten()
                    .map(|extra| QueryExpansions {
                        related: Some(
                            extra
                                .iter()
                                .filter_map(Value::as_str)
                                .take(MAX_EXPANSION_TERMS)
                                .map(str::to_owned)
                                .collect(),
                        ),
                        ..QueryExpansions::default()
                    });
                let hits = ranked(wake.notes, &queries, expansions, wake.surfaced, SEARCH_HITS);
                if hits.is_empty() {
                    return ("No note matches.".to_owned(), false);
                }
                (listing(&hits), false)
            }
            Some("read") => {
                let Some(path) = text_arg(call, "path") else {
                    return ("read needs a path".to_owned(), true);
                };
                match wake.notes.iter().find(|note| note.key == path) {
                    Some(note) => (head(&note.body, READ_CAP), false),
                    None => (format!("No note at {path}."), true),
                }
            }
            _ => ("operation must be search or read".to_owned(), true),
        },
        ACTIVITY_TOOL => {
            let count = call
                .arguments
                .get("count")
                .and_then(Value::as_u64)
                .map_or(ACTIVITY_MAX, |count| {
                    usize::try_from(count).unwrap_or(ACTIVITY_MAX)
                })
                .clamp(1, ACTIVITY_MAX);
            let start = wake.activity.len().saturating_sub(count);
            (wake.activity[start..].join("\n"), false)
        }
        NUDGE_TOOL => {
            let (Some(path), Some(hint)) = (text_arg(call, "path"), text_arg(call, "hint")) else {
                return ("nudge needs a path and a hint".to_owned(), true);
            };
            if !wake.candidates.iter().any(|note| note.path == path) {
                return (
                    format!("{path} is not one of the candidates in this update"),
                    true,
                );
            }
            if wake.surfaced.contains(path) || outcome.nudges.iter().any(|n| n.path == path) {
                return (format!("{path} was already pointed out"), true);
            }
            if let Some(problem) = hint_problem(hint) {
                return (problem, true);
            }
            outcome.nudges.push(Nudge::new(path, hint));
            ("Noted.".to_owned(), false)
        }
        other => (format!("there is no tool named {other}"), true),
    }
}

/// The session entries the helper's `recent_activity` tool reads, as text lines.
pub fn activity_lines(entries: &[Value]) -> Vec<String> {
    entries
        .iter()
        .filter_map(|entry| {
            let kind = entry.get("type").and_then(Value::as_str)?;
            if kind == "custom" || kind == "custom_message" {
                let custom = entry
                    .get("customType")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if custom.starts_with("omo-kibitzer:")
                    || custom.starts_with("omo-memory:")
                    || HIDDEN_TYPES.contains(&custom)
                {
                    return None;
                }
            }
            let turns = crate::engine::conversation_turns(std::slice::from_ref(entry));
            let turn = turns.into_iter().next()?;
            Some(format!(
                "[{}] {}",
                turn.role,
                head(&crate::redact::redact_secret_like_material(&turn.text), 600)
                    .replace('\n', " ")
            ))
        })
        .collect()
}

/// The session entries whose `activity_lines` are the newest `ACTIVITY_MAX` lines of the whole
/// history (every branch, append order), oldest first: all the `recent_activity` tool can return.
/// `activity_lines` maps each entry on its own (no state carried between entries), and only a
/// `message` entry of the user or the assistant with non-blank text makes a line, exactly one; so
/// the newest `ACTIVITY_MAX` such entries, in history order, make the last lines of every entry.
// PERF-DIVERGENCE(memory-surface.md §6.3): the wake copied the whole history (`get_entries`);
// this walks it newest first and materializes user and assistant messages only until it has the
// newest `ACTIVITY_MAX` that make a line.
pub fn activity_entries(session: &dyn maho_ext_api::SessionManager) -> Vec<Value> {
    let mut newest = Vec::with_capacity(ACTIVITY_MAX);
    session.for_each_entry_rev_where(&is_activity_message, &mut |entry| {
        let entry = crate::engine_session::entry_value(entry);
        if !crate::engine::conversation_turns(std::slice::from_ref(&entry)).is_empty() {
            newest.push(entry);
        }
        if newest.len() == ACTIVITY_MAX {
            std::ops::ControlFlow::Break(())
        } else {
            std::ops::ControlFlow::Continue(())
        }
    });
    newest.reverse();
    newest
}

/// What an admitted wake reads from the main session.
#[derive(Clone, Debug, Default)]
pub struct SessionRead {
    /// The entries of the `recent_activity` tool ([`activity_entries`]).
    pub activity: Vec<Value>,
    /// The texts the candidates are ranked by.
    pub recall: RecallInput,
    /// The newest [`MENTION_ENTRIES`] entries: a note they name is no candidate.
    pub recent: Vec<Value>,
}

pub fn read_session(session: &dyn maho_ext_api::SessionManager) -> SessionRead {
    let mut recent = Vec::with_capacity(MENTION_ENTRIES);
    session.for_each_entry_rev_where(&|_| true, &mut |entry| {
        recent.push(crate::engine_session::entry_value(entry));
        if recent.len() == MENTION_ENTRIES {
            std::ops::ControlFlow::Break(())
        } else {
            std::ops::ControlFlow::Continue(())
        }
    });
    SessionRead {
        activity: activity_entries(session),
        recall: crate::engine_recall::recall_input(session, ""),
        recent,
    }
}

/// Whether an entry, in its resident form, may make an activity line. It reads only the short
/// `type` and `message.role` fields, which are never resident tokens.
pub(crate) fn is_activity_message(entry: &Value) -> bool {
    entry.get("type").and_then(Value::as_str) == Some("message")
        && matches!(
            entry.pointer("/message/role").and_then(Value::as_str),
            Some("user" | "assistant")
        )
}

/// The hidden message carrying delivered nudges.
pub fn recall_text(nudges: &[Nudge]) -> String {
    let items: Vec<String> = nudges
        .iter()
        .map(|nudge| format!("- {}: {}", nudge.path, nudge.content))
        .collect();
    format!(
        "<memory_advisor>\nThe memory advisor flagged stored notes that may bear on the current \
         work. They are hints recorded in earlier sessions and may be out of date: open the note \
         and check it before acting on it.\n{}\n</memory_advisor>",
        items.join("\n")
    )
}

pub fn recall_message(nudges: &[Nudge]) -> CustomMessage {
    CustomMessage {
        custom_type: crate::cards::KIBITZER_RECALL.to_owned(),
        content: vec![ToolContent::text(recall_text(nudges))],
        display: false,
        details: Some(json!({
            "paths": nudges.iter().map(|nudge| nudge.path.clone()).collect::<Vec<_>>()
        })),
    }
}

/// The data of an `omo-kibitzer:nudged` entry.
pub fn nudged_entry(nudges: &[Nudge], via: DeliveryVia) -> Value {
    json!({
        "version": 1,
        "nudges": nudges
            .iter()
            .map(|nudge| json!({"path": nudge.path, "hint": nudge.content}))
            .collect::<Vec<_>>(),
        "via": via.as_str(),
    })
}

/// A message (and its entry) the extension should send now.
#[derive(Clone, Debug)]
pub struct Delivery {
    pub session: String,
    pub via: DeliveryVia,
    pub nudges: Vec<Nudge>,
}

impl Delivery {
    pub fn message(&self) -> CustomMessage {
        recall_message(&self.nudges)
    }

    pub fn entry(&self) -> Value {
        nudged_entry(&self.nudges, self.via)
    }
}

#[derive(Default)]
struct SessionHelper {
    feed: Feed,
    /// The latest prompt; at a prompt wake the session history does not hold it yet.
    prompt: String,
    conversation: Conversation,
    surfaced: BTreeSet<String>,
    /// Candidate paths a completed wake already judged; listing them again starts no wake.
    offered: BTreeSet<String>,
    /// When the latest wakes that accepted a nudge ended, at most [`NUDGE_COOLDOWN_LIMIT`].
    nudged_at: VecDeque<Instant>,
    running: bool,
    task: Option<tokio::task::AbortHandle>,
    wakes_this_turn: u64,
    results_this_turn: u64,
    failures: u32,
    backoff_until: Option<Instant>,
    unavailable_reported: bool,
    scope: ProjectScope,
    links: Option<Vec<(PathBuf, PathBuf)>>,
}

impl SessionHelper {
    fn may_wake(&self, now: Instant) -> bool {
        !self.running
            && self.feed.has_fresh()
            && self.backoff_until.is_none_or(|until| now >= until)
            && self.wakes_this_turn < 1 + self.results_this_turn / TOOL_RESULTS_PER_EXTRA_WAKE
            && !self.cooling_down(now)
    }

    fn cooling_down(&self, now: Instant) -> bool {
        self.nudged_at.len() >= NUDGE_COOLDOWN_LIMIT
            && self
                .nudged_at
                .front()
                .is_some_and(|at| now.duration_since(*at) < NUDGE_COOLDOWN_WINDOW)
    }

    fn charge_cooldown(&mut self, now: Instant) {
        self.nudged_at.push_back(now);
        if self.nudged_at.len() > NUDGE_COOLDOWN_LIMIT {
            self.nudged_at.pop_front();
        }
    }
}

/// The backoff after `failures` consecutive failed wakes, once the streak reaches four.
pub fn backoff_after(failures: u32) -> Option<Duration> {
    let over = failures.checked_sub(FAILURES_BEFORE_BACKOFF)?;
    let factor = 1u32.checked_shl(over.min(20)).unwrap_or(u32::MAX);
    Some(BACKOFF_START.saturating_mul(factor).min(BACKOFF_CAP))
}

/// Everything a wake needs from the session that triggered it.
pub struct WakeRequest {
    pub session: String,
    pub store: MemoryStore,
    pub config: EngineConfig,
    pub model: Arc<dyn HelperModel>,
}

/// What a finished wake asks the extension to do. Its accepted nudges are held for the next tool
/// result or prompt; they never start a turn of their own.
#[derive(Debug, Default)]
pub struct WakeReport {
    /// An `omo-kibitzer:gate` entry to append.
    pub gate: Option<Value>,
}

/// The advisor of one process: per-session feeds, helper conversations and held nudges.
pub struct Advisor {
    kibitzer: Kibitzer,
    sessions: Mutex<HashMap<String, SessionHelper>>,
    root: PathBuf,
    cwd: PathBuf,
    view: Value,
}

impl Advisor {
    pub fn new(root: &Path, cwd: &Path, view: &Value) -> Self {
        Self {
            kibitzer: Kibitzer::new(),
            sessions: Mutex::default(),
            root: root.to_path_buf(),
            cwd: cwd.to_path_buf(),
            view: view.clone(),
        }
    }

    fn with<T>(&self, session: &str, f: impl FnOnce(&mut SessionHelper) -> T) -> T {
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        f(sessions.entry(session.to_owned()).or_default())
    }

    /// The machine-wide wake slot directory.
    pub fn slots_dir(&self) -> PathBuf {
        self.root.join("recall-wake")
    }

    /// A new user prompt: feed it and start a new turn's wake allowance.
    pub fn on_prompt(&self, session: &str, prompt: &str, settings: &Settings) {
        let line = event_line(FeedEvent::Prompt(prompt), settings.caps);
        self.with(session, |state| {
            state.feed.push(line);
            state.prompt = prompt.to_owned();
            state.wakes_this_turn = 0;
            state.results_this_turn = 0;
        });
    }

    /// The nudges held for the next prompt, as a block for the hidden recall message.
    pub fn drain_for_prompt(&self, session: &str) -> Option<Delivery> {
        let nudges = self.kibitzer.drain_for_prompt(session);
        (!nudges.is_empty()).then(|| Delivery {
            session: session.to_owned(),
            via: DeliveryVia::Prompt,
            nudges,
        })
    }

    /// A tool call started: feed it, and return the project it touched for the first time when
    /// `memory.project_scope.nudge` asks for a notice.
    pub fn on_tool_call(
        &self,
        session: &str,
        call_id: &str,
        name: &str,
        args: &Value,
        bound: &str,
        settings: &Settings,
    ) -> Option<Touched> {
        self.kibitzer.mark_tool_started(session, call_id);
        let line = event_line(FeedEvent::ToolCall { name, args }, settings.caps);
        let file = crate::project_scope::file_of(name, args);
        self.with(session, |state| {
            state.feed.push(line);
            let file = file?;
            if state.links.is_none() {
                state.links = Some(crate::project_scope::symlink_roots(
                    &self.cwd,
                    &crate::identity_layout::home_directory(),
                    &self.root,
                ));
            }
            let links = state.links.as_deref().unwrap_or_default();
            let touched = crate::project_scope::touched_project(
                &file, &self.cwd, bound, &self.root, &self.view, links,
            )?;
            let first = state.scope.touch(&touched.identity);
            (first && settings.project_nudge).then_some(touched)
        })
    }

    /// A tool result arrived: feed it, and steer held nudges in when the gate admits it.
    pub fn on_tool_result(
        &self,
        session: &str,
        call_id: &str,
        name: &str,
        output: &str,
        gate: ToolResultGate,
        settings: &Settings,
    ) -> Option<Delivery> {
        self.kibitzer.mark_tool_finished(session, call_id);
        let line = event_line(FeedEvent::ToolResult { name, output }, settings.caps);
        self.with(session, |state| {
            state.feed.push(line);
            state.results_this_turn += 1;
        });
        match self.kibitzer.steer(session, gate) {
            Ok(DeliveryOutcome::Delivered { via, nudges }) => Some(Delivery {
                session: session.to_owned(),
                via,
                nudges,
            }),
            _ => None,
        }
    }

    /// The outcome of sending a steer.
    pub fn delivered(&self, delivery: &Delivery, sent: bool) {
        if sent {
            self.kibitzer
                .mark_delivered(&delivery.session, &delivery.nudges);
        } else {
            self.kibitzer.mark_steer_failed(&delivery.session);
        }
    }

    /// The assistant's latest text at a turn end.
    pub fn on_assistant(&self, session: &str, text: &str, settings: &Settings) {
        if text.trim().is_empty() {
            return;
        }
        let line = event_line(FeedEvent::Assistant(text), settings.caps);
        self.with(session, |state| state.feed.push(line));
    }

    /// An accepted compaction: the project notices may be shown again. The notes surfaced so far
    /// (here and in the recall ledger) stay surfaced for the rest of the session.
    pub fn on_compact(&self, session: &str) {
        self.with(session, |state| state.scope.reset_notices());
    }

    /// Session shutdown: drop held nudges and cancel a running wake.
    pub fn on_shutdown(&self, session: &str) {
        self.kibitzer.on_session_shutdown(session);
        let removed = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(session);
        if let Some(task) = removed.and_then(|state| state.task) {
            task.abort();
        }
    }

    /// Data for the one `omo-kibitzer:unavailable` entry of a session, the first time only.
    pub fn unavailable(&self, session: &str, category: &str, cause: &str) -> Option<Value> {
        self.with(session, |state| {
            if state.unavailable_reported {
                return None;
            }
            state.unavailable_reported = true;
            Some(json!({"version": 1, "category": category, "cause": cause}))
        })
    }

    /// Projects touched in this session, most recent first, for helper candidates.
    fn recent_projects(&self, session: &str) -> Vec<String> {
        self.with(session, |state| state.scope.recent())
    }

    /// Whether a wake could start now: new events, no wake running, inside the turn's allowance,
    /// not backing off and not cooling down after recent nudges. Cheap, so callers check it before gathering a wake's inputs.
    pub fn wake_due(&self, session: &str) -> bool {
        let now = Instant::now();
        self.with(session, |state| state.may_wake(now))
    }

    /// Start a wake when the session's state allows one; `None` when it does not. The returned
    /// future runs the helper and must be spawned by the caller. `read` gives the session
    /// entries of the `recent_activity` tool (`activity_entries`); it is called only once the wake
    /// is admitted.
    pub fn begin_wake(
        self: &Arc<Self>,
        request: WakeRequest,
        child_session: bool,
        read: impl FnOnce() -> SessionRead,
    ) -> Option<Pin<Box<dyn Future<Output = WakeReport> + Send>>> {
        let settings = Settings::from_config(&request.config);
        if child_session || !settings.enabled {
            return None;
        }
        let now = Instant::now();
        if !self.with(&request.session, |state| state.may_wake(now)) {
            return None;
        }
        // A wake that finds no free slot is skipped, not started: it must not use up the turn's
        // allowance, so the slot is taken before any session state changes.
        let slot = crate::engine::take_slot(
            &self.slots_dir(),
            settings.max_concurrent_wakes,
            "memory-recall-wake",
        )?;
        let ready = self.with(&request.session, |state| {
            if !state.may_wake(now) {
                return None;
            }
            state.running = true;
            state.wakes_this_turn += 1;
            state.feed.consume();
            Some((
                state.feed.render(),
                state.prompt.clone(),
                state.surfaced.clone(),
                state.offered.clone(),
                std::mem::take(&mut state.conversation),
            ))
        });
        let (events, prompt, mut surfaced, offered, mut conversation) = ready?;
        // PERF-DIVERGENCE(memory-surface.md §6.3): the entries were read before admission, so a
        // refused wake paid for them too; they are read only for an admitted wake.
        let SessionRead {
            activity,
            mut recall,
            recent,
        } = read();
        recall.lead_with(&prompt);
        let advisor = Arc::clone(self);
        let projects = if settings.project_recall {
            self.recent_projects(&request.session)
        } else {
            Vec::new()
        };
        Some(Box::pin(async move {
            let _slot = slot;
            // Reading the notes runs git; keep it off the async worker.
            let (store, session, root) = (
                request.store.clone(),
                request.session.clone(),
                advisor.root.clone(),
            );
            let gathered = crate::engine::off_worker(move || {
                let mut notes = unsuppressed_notes(&store, None);
                let mut seen = ledger_surfaced(&store, &session, &notes);
                for identity in projects {
                    let project = MemoryStore::new(&root, &identity);
                    notes.extend(unsuppressed_notes(&project, Some(&identity)));
                }
                seen.extend(mentioned(&notes, &recent));
                (notes, seen)
            })
            .await;
            let (notes, seen) = match gathered {
                Ok(gathered) => gathered,
                Err(cause) => {
                    let report =
                        advisor.finish_wake(&request, &settings, conversation, 0, Err(cause));
                    return report;
                }
            };
            surfaced.extend(seen);
            // Judged notes are dropped after the ranking, not before it: excluding them from the
            // ranking would only promote weaker matches to judge next.
            let mut candidates = candidates(
                &notes,
                &recall,
                &surfaced,
                settings.max_items.max(MIN_CANDIDATES),
            );
            candidates.retain(|note| !offered.contains(&note.path));
            if candidates.is_empty() {
                advisor.skip_wake(&request.session, conversation);
                return WakeReport::default();
            }
            let activity = activity_lines(&activity);
            let result = tokio::time::timeout(
                WAKE_TIMEOUT,
                run_wake(
                    request.model.as_ref(),
                    &mut conversation,
                    Wake {
                        settings: &settings,
                        notes: &notes,
                        candidates: &candidates,
                        events,
                        activity: &activity,
                        surfaced: &surfaced,
                    },
                ),
            )
            .await
            .unwrap_or_else(|_| Err("the helper did not finish within 120s".to_owned()));
            if let Ok(outcome) = &result {
                let (store, session, nudges) = (
                    request.store.clone(),
                    request.session.clone(),
                    outcome.nudges.clone(),
                );
                let recorded = crate::engine::off_worker(move || {
                    record_surfaced(&store, &session, &notes, &nudges);
                })
                .await;
                if let Err(cause) = recorded {
                    crate::engine::warn(&format!("memory advisor ledger: {cause}"));
                }
            }
            let count = candidates.len();
            if result.is_ok() {
                advisor.with(&request.session, |state| {
                    state
                        .offered
                        .extend(candidates.into_iter().map(|note| note.path));
                });
            }
            advisor.finish_wake(&request, &settings, conversation, count, result)
        }))
    }

    /// End a wake that had nothing new to judge: no model ran, so no failure streak changes.
    fn skip_wake(&self, session: &str, conversation: Conversation) {
        self.with(session, |state| {
            state.running = false;
            state.task = None;
            state.conversation = conversation;
        });
    }

    fn finish_wake(
        &self,
        request: &WakeRequest,
        settings: &Settings,
        conversation: Conversation,
        candidate_count: usize,
        result: Result<WakeOutcome, String>,
    ) -> WakeReport {
        let session = request.session.as_str();
        let mut report = WakeReport::default();
        self.with(session, |state| {
            state.running = false;
            state.task = None;
            match &result {
                Ok(outcome) => {
                    state.conversation = conversation;
                    state.failures = 0;
                    state.backoff_until = None;
                    for nudge in &outcome.nudges {
                        state.surfaced.insert(nudge.path.clone());
                    }
                    if !outcome.nudges.is_empty() {
                        state.charge_cooldown(Instant::now());
                    }
                }
                Err(cause) => {
                    state.failures = state.failures.saturating_add(1);
                    if let Some(wait) = backoff_after(state.failures) {
                        state.backoff_until = Some(Instant::now() + wait);
                        report.gate = Some(json!({
                            "version": 1,
                            "status": "failed",
                            "cause": cause,
                            "model": request.model.label(),
                            "category": settings.category,
                            "candidateCount": candidate_count,
                            "consecutiveFailures": state.failures,
                            "wake": state.wakes_this_turn,
                        }));
                    }
                }
            }
        });
        if let Ok(outcome) = result {
            self.kibitzer.accept(session, &outcome.nudges);
        }
        report
    }

    /// Remember the task running a wake, so shutdown can cancel it.
    pub fn track(&self, session: &str, task: tokio::task::AbortHandle) {
        self.with(session, |state| {
            if state.running {
                state.task = Some(task);
            }
        });
    }

    /// The hidden notice for a project touched for the first time.
    pub fn project_notice(&self, touched: &Touched) -> CustomMessage {
        crate::project_scope::notice_message(touched, &self.root)
    }
}

/// The helper model: the first model of category `memory.recall.category` the registry knows
/// and has credentials for, else the session model. The category is the configured one layered on
/// the built-in table, so the default `quick` resolves to a fast model without configuration.
pub fn resolve_model(
    registry: &Arc<dyn ModelRegistry>,
    session_model: Option<&Model>,
    config: &EngineConfig,
    settings: &Settings,
    cwd: &Path,
) -> Result<Arc<dyn HelperModel>, String> {
    let model = pick_model(registry.as_ref(), session_model, config, &settings.category)?;
    Ok(Arc::new(RegistryHelperModel {
        registry: Arc::clone(registry),
        model,
        cwd: cwd.to_path_buf(),
    }))
}

fn pick_model(
    registry: &dyn ModelRegistry,
    session_model: Option<&Model>,
    config: &EngineConfig,
    category: &str,
) -> Result<Model, String> {
    let candidates = config.category_candidates(category);
    candidates
        .iter()
        .filter_map(|reference| {
            let (provider, id) = reference.split_once('/')?;
            registry.find(provider, id)
        })
        .find(|model| registry.has_configured_auth(model))
        .or_else(|| session_model.cloned())
        .ok_or_else(|| {
            if candidates.is_empty() {
                format!("category {category} has no model and the session has none")
            } else {
                format!(
                    "no model of category {category} is available ({})",
                    candidates.join(", ")
                )
            }
        })
}

/// A [`HelperModel`] backed by the session's model registry.
pub struct RegistryHelperModel {
    pub registry: Arc<dyn ModelRegistry>,
    pub model: Model,
    pub cwd: PathBuf,
}

fn provider_messages(conversation: &[HelperMessage]) -> Vec<maho_ai::types::Message> {
    use maho_ai::types::{ContentBlock, Message, ToolResultMessage, UserContent, UserMessage};
    let now = jiff::Timestamp::now().as_millisecond();
    conversation
        .iter()
        .filter_map(|message| match message {
            HelperMessage::User(text) => Some(Message::User(UserMessage {
                details: None,
                content: UserContent::Text(text.clone()),
                timestamp: now,
            })),
            HelperMessage::Assistant { raw, .. } => raw.clone().map(Message::Assistant),
            HelperMessage::ToolResult {
                call_id,
                name,
                text,
                is_error,
            } => Some(Message::ToolResult(ToolResultMessage {
                tool_call_id: call_id.clone(),
                tool_name: name.clone(),
                content: vec![ContentBlock::text(text.clone())],
                details: None,
                usage: None,
                nested_calls: None,
                added_tool_names: None,
                is_error: *is_error,
                timestamp: now,
            })),
        })
        .collect()
}

impl HelperModel for RegistryHelperModel {
    fn respond(
        &self,
        system: String,
        conversation: Vec<HelperMessage>,
        tools: Vec<maho_ai::types::Tool>,
    ) -> HelperFuture {
        let registry = Arc::clone(&self.registry);
        let model = self.model.clone();
        let cwd = self.cwd.to_string_lossy().into_owned();
        Box::pin(async move {
            let auth = registry
                .get_api_key_and_headers(&model)
                .await
                .map_err(|error| error.message)?;
            let context = maho_ai::types::Context {
                system_prompt: Some(system),
                messages: provider_messages(&conversation),
                tools: Some(tools),
                active_tool_names: None,
            };
            let mut options = maho_ai::types::SimpleStreamOptions::default();
            options.stream.request.api_key = auth.auth.api_key;
            options.stream.request.headers = auth.auth.headers;
            options.stream.request.env = auth.env;
            options.stream.request.cwd = Some(cwd);
            options.stream.extra_body = auth.extra_body;
            let stream = registry
                .stream_simple(&model, &context, Some(options))
                .map_err(|error| error.message)?;
            let outcome = loop {
                match stream.next().await {
                    Err(error) => break Err(error.message),
                    Ok(None) => break Err("the helper's reply ended early".to_owned()),
                    Ok(Some(maho_ai::types::AssistantMessageEvent::Done { message, .. })) => {
                        break Ok(message);
                    }
                    Ok(Some(maho_ai::types::AssistantMessageEvent::Error { error, .. })) => {
                        break Err(error
                            .error_message
                            .filter(|message| !message.is_empty())
                            .unwrap_or_else(|| "the helper request failed".to_owned()));
                    }
                    Ok(Some(_)) => {}
                }
            };
            let _ignored = stream.cancel().await;
            let message = outcome?;
            let mut reply = HelperReply::default();
            for block in &message.content {
                match block {
                    maho_ai::types::ContentBlock::Text(text) => reply.text.push_str(&text.text),
                    maho_ai::types::ContentBlock::ToolCall(call) => reply.calls.push(HelperCall {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        arguments: Value::Object(call.arguments.clone()),
                    }),
                    _ => {}
                }
            }
            reply.raw = Some(Arc::new(message));
            Ok(reply)
        })
    }

    fn label(&self) -> String {
        format!("{}/{}", self.model.provider, self.model.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scripted {
        replies: Mutex<VecDeque<HelperReply>>,
        calls: Mutex<usize>,
    }

    impl Scripted {
        fn new(replies: Vec<HelperReply>) -> Self {
            Self {
                replies: Mutex::new(replies.into()),
                calls: Mutex::new(0),
            }
        }

        fn turns(&self) -> usize {
            *self.calls.lock().expect("calls")
        }
    }

    impl HelperModel for Scripted {
        fn respond(
            &self,
            _system: String,
            _conversation: Vec<HelperMessage>,
            _tools: Vec<maho_ai::types::Tool>,
        ) -> HelperFuture {
            *self.calls.lock().expect("calls") += 1;
            let reply = self
                .replies
                .lock()
                .expect("replies")
                .pop_front()
                .unwrap_or_default();
            Box::pin(async move { Ok(reply) })
        }

        fn label(&self) -> String {
            "test/scripted".to_owned()
        }
    }

    fn calls(list: &[(&str, Value)]) -> HelperReply {
        HelperReply {
            text: String::new(),
            calls: list
                .iter()
                .enumerate()
                .map(|(index, (name, arguments))| HelperCall {
                    id: format!("c{index}"),
                    name: (*name).to_owned(),
                    arguments: arguments.clone(),
                })
                .collect(),
            raw: None,
        }
    }

    fn settings() -> Settings {
        Settings::from_config(&EngineConfig::default())
    }

    fn note(key: &str, description: &str, body: &str) -> Note {
        Note {
            key: key.to_owned(),
            description: description.to_owned(),
            body: body.to_owned(),
        }
    }

    fn candidate(path: &str) -> RecallCandidate {
        RecallCandidate {
            path: path.to_owned(),
            description: "how to build".to_owned(),
            excerpt: String::new(),
            score: 1.0,
        }
    }

    async fn wake_with(
        model: &Scripted,
        settings: &Settings,
        candidates: &[RecallCandidate],
    ) -> (WakeOutcome, Conversation) {
        let notes = vec![
            note(
                "notes/build.md",
                "how to build",
                "use scripts/verify-local.sh",
            ),
            note("notes/deploy.md", "deploys", "deploy on fridays"),
        ];
        let surfaced = BTreeSet::new();
        let mut conversation = Conversation::default();
        let outcome = run_wake(
            model,
            &mut conversation,
            Wake {
                settings,
                notes: &notes,
                candidates,
                events: "[prompt] run the tests".to_owned(),
                activity: &["[user] run the tests".to_owned()],
                surfaced: &surfaced,
            },
        )
        .await
        .expect("wake");
        (outcome, conversation)
    }

    fn error_results(conversation: &Conversation) -> Vec<String> {
        conversation
            .messages
            .iter()
            .filter_map(|message| match message {
                HelperMessage::ToolResult {
                    text,
                    is_error: true,
                    ..
                } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn a_nudge_for_an_offered_note_is_accepted() {
        let model = Scripted::new(vec![calls(&[(
            NUDGE_TOOL,
            json!({"path": "notes/build.md", "hint": "The build note names scripts/verify-local.sh as the test entry point."}),
        )])]);
        let candidate = vec![candidate("notes/build.md")];
        let (outcome, _) = wake_with(&model, &settings(), &candidate).await;
        assert_eq!(outcome.nudges.len(), 1);
        assert_eq!(outcome.nudges[0].path, "notes/build.md");
    }

    #[tokio::test]
    async fn a_nudge_for_a_note_only_a_search_found_is_refused() {
        let model = Scripted::new(vec![
            calls(&[(
                MEMORY_TOOL,
                json!({"operation": "search", "query": "deploy"}),
            )]),
            calls(&[(
                NUDGE_TOOL,
                json!({"path": "notes/deploy.md", "hint": "Deploys happen on Fridays."}),
            )]),
        ]);
        let (outcome, conversation) = wake_with(&model, &settings(), &[]).await;
        assert!(outcome.nudges.is_empty());
        assert_eq!(error_results(&conversation).len(), 1);
    }

    #[tokio::test]
    async fn long_or_secret_hints_are_refused() {
        let candidate = vec![candidate("notes/build.md")];
        let long = format!("The build note {}", "x".repeat(HINT_MAX_CHARS));
        let model = Scripted::new(vec![
            calls(&[(NUDGE_TOOL, json!({"path": "notes/build.md", "hint": long}))]),
            calls(&[(
                NUDGE_TOOL,
                json!({"path": "notes/build.md", "hint": "The build key is sk-abc123def456ghi789."}),
            )]),
        ]);
        let (outcome, conversation) = wake_with(&model, &settings(), &candidate).await;
        assert!(outcome.nudges.is_empty());
        assert_eq!(error_results(&conversation).len(), 2);
    }

    #[tokio::test]
    async fn the_call_past_the_tool_budget_is_refused_and_ends_the_wake() {
        let view = json!({"memory": {"recall": {"tool_budget": 2}}});
        let settings = Settings::from_config(&EngineConfig::for_identity(&view, "x"));
        let search = || {
            (
                MEMORY_TOOL,
                json!({"operation": "search", "query": "build"}),
            )
        };
        let model = Scripted::new(vec![
            calls(&[search(), search()]),
            calls(&[search()]),
            calls(&[search()]),
        ]);
        let (outcome, conversation) = wake_with(&model, &settings, &[]).await;
        assert_eq!(outcome.tool_calls, 2);
        assert_eq!(model.turns(), 2);
        let errors = error_results(&conversation);
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("budget"));
    }

    #[test]
    fn without_query_expansion_the_memory_tool_has_no_expansion_field() {
        let off = helper_tools(false);
        assert!(off[0].parameters["properties"].get("expand").is_none());
        let on = helper_tools(true);
        assert!(on[0].parameters["properties"].get("expand").is_some());
        assert!(off.iter().any(|tool| tool.name == NUDGE_TOOL));
    }

    #[test]
    fn a_long_tool_result_is_fed_within_its_cap() {
        let output = "y".repeat(10_000);
        let body = event_body(
            FeedEvent::ToolResult {
                name: "bash",
                output: &output,
            },
            settings().caps,
        );
        assert!(body.chars().count() <= 600);
        let line = event_line(
            FeedEvent::ToolResult {
                name: "bash",
                output: &output,
            },
            settings().caps,
        );
        assert!(line.chars().count() <= 600 + "[tool_result bash] ".len());
    }

    #[test]
    fn the_feed_keeps_the_newest_sixteen_events_and_counts_the_rest() {
        let mut feed = Feed::default();
        for index in 0..20 {
            feed.push(format!("event {index}"));
        }
        let rendered = feed.render();
        assert!(rendered.starts_with("(4 earlier events folded)"));
        assert!(rendered.contains("event 19"));
        assert!(!rendered.contains("event 3\n"));
    }

    fn advisor(dir: &Path) -> Arc<Advisor> {
        Arc::new(Advisor::new(dir, dir, &json!({})))
    }

    const RUNNING: ToolResultGate = ToolResultGate {
        has_pending_messages: false,
        is_idle: false,
    };

    #[test]
    fn a_held_nudge_is_steered_at_a_running_tool_result_or_carried_by_the_next_prompt() {
        let dir = tempfile::tempdir().expect("dir");
        let advisor = advisor(dir.path());
        let nudge = Nudge::new("notes/build.md", "The build note names the test script.");
        advisor.kibitzer.accept("s1", std::slice::from_ref(&nudge));
        advisor.on_tool_call("s1", "t1", "bash", &json!({}), "me", &settings());
        let delivery = advisor
            .on_tool_result("s1", "t1", "bash", "ok", RUNNING, &settings())
            .expect("steer");
        assert_eq!(delivery.via, DeliveryVia::Steer);
        assert_eq!(
            delivery.message().custom_type,
            crate::cards::KIBITZER_RECALL
        );
        assert_eq!(delivery.entry()["via"], "steer");
        assert_eq!(delivery.entry()["nudges"][0]["path"], "notes/build.md");
        advisor.delivered(&delivery, true);
        assert!(advisor.drain_for_prompt("s1").is_none());

        advisor.kibitzer.accept("s2", std::slice::from_ref(&nudge));
        let pending = ToolResultGate {
            has_pending_messages: true,
            is_idle: false,
        };
        assert!(
            advisor
                .on_tool_result("s2", "t1", "bash", "ok", pending, &settings())
                .is_none()
        );
        let carried = advisor.drain_for_prompt("s2").expect("prompt");
        assert_eq!(carried.entry()["via"], "prompt");
        assert!(recall_text(&carried.nudges).contains("notes/build.md: The build note"));
    }

    #[test]
    fn a_failed_steer_keeps_the_nudge_for_a_later_boundary() {
        let dir = tempfile::tempdir().expect("dir");
        let advisor = advisor(dir.path());
        advisor
            .kibitzer
            .accept("s1", &[Nudge::new("notes/a.md", "A fact.")]);
        let delivery = advisor
            .on_tool_result("s1", "t1", "bash", "ok", RUNNING, &settings())
            .expect("steer");
        advisor.delivered(&delivery, false);
        assert!(
            advisor
                .on_tool_result("s1", "t2", "bash", "ok", RUNNING, &settings())
                .is_some()
        );
    }

    #[test]
    fn no_model_is_reported_once_per_session() {
        let dir = tempfile::tempdir().expect("dir");
        let advisor = advisor(dir.path());
        let first = advisor
            .unavailable("s1", "quick", "no model")
            .expect("entry");
        assert_eq!(first["category"], "quick");
        assert!(advisor.unavailable("s1", "quick", "no model").is_none());
        assert!(advisor.unavailable("s2", "quick", "no model").is_some());
    }

    fn request(dir: &Path, model: Arc<dyn HelperModel>, config: EngineConfig) -> WakeRequest {
        let store = MemoryStore::new(dir, "proj-12345678");
        store.open().expect("open");
        WakeRequest {
            session: "s1".to_owned(),
            store,
            config,
            model,
        }
    }

    fn commit_build_note(dir: &Path) -> MemoryStore {
        let store = MemoryStore::new(dir, "proj-12345678");
        store.open().expect("open");
        std::fs::create_dir_all(store.paths.repo.join("notes")).expect("notes");
        std::fs::write(
            store.paths.repo.join("notes/build.md"),
            "---\ndescription: how to run the tests\n---\nRun the tests with scripts/verify-local.sh.\n",
        )
        .expect("note");
        store
            .commit_paths(&["notes/build.md".to_owned()], "note")
            .expect("commit");
        store
    }

    #[test]
    fn a_held_wake_slot_means_no_wake_starts() {
        let dir = tempfile::tempdir().expect("dir");
        let advisor = advisor(dir.path());
        let view = json!({"memory": {"recall": {"max_concurrent_wakes": 1}}});
        let config = EngineConfig::for_identity(&view, "proj-12345678");
        let _held =
            crate::engine::take_slot(&advisor.slots_dir(), 1, "other-session").expect("slot");
        advisor.on_prompt("s1", "run the tests", &settings());
        let model: Arc<dyn HelperModel> = Arc::new(Scripted::new(Vec::new()));
        assert!(
            advisor
                .begin_wake(
                    request(dir.path(), model, config),
                    false,
                    SessionRead::default
                )
                .is_none()
        );
    }

    #[test]
    fn a_child_session_or_a_turn_without_new_events_does_not_wake() {
        let dir = tempfile::tempdir().expect("dir");
        let advisor = advisor(dir.path());
        let model: Arc<dyn HelperModel> = Arc::new(Scripted::new(Vec::new()));
        assert!(
            advisor
                .begin_wake(
                    request(dir.path(), Arc::clone(&model), EngineConfig::default()),
                    false,
                    SessionRead::default
                )
                .is_none()
        );
        advisor.on_prompt("s1", "run the tests", &settings());
        assert!(
            advisor
                .begin_wake(
                    request(dir.path(), model, EngineConfig::default()),
                    true,
                    SessionRead::default
                )
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_nudge_accepted_after_the_last_tool_result_waits_for_the_next_prompt() {
        let dir = tempfile::tempdir().expect("dir");
        let advisor = advisor(dir.path());
        commit_build_note(dir.path());
        advisor.on_prompt("s1", "please run the tests", &settings());
        let model: Arc<dyn HelperModel> = Arc::new(Scripted::new(vec![
            calls(&[(
                MEMORY_TOOL,
                json!({"operation": "search", "query": "verify-local tests"}),
            )]),
            calls(&[(
                NUDGE_TOOL,
                json!({"path": "notes/build.md", "hint": "The tests run through scripts/verify-local.sh."}),
            )]),
        ]));
        let wake = advisor
            .begin_wake(
                request(dir.path(), model, EngineConfig::default()),
                false,
                SessionRead::default,
            )
            .expect("a wake");
        assert!(wake.await.gate.is_none());
        let delivery = advisor.drain_for_prompt("s1").expect("held for the prompt");
        assert_eq!(delivery.entry()["via"], "prompt");
    }

    #[tokio::test]
    async fn a_note_the_helper_passed_over_does_not_reach_the_model_again() {
        let dir = tempfile::tempdir().expect("dir");
        let advisor = advisor(dir.path());
        commit_build_note(dir.path());
        let model = Arc::new(Scripted::new(Vec::new()));
        for _ in 0..2 {
            advisor.on_prompt("s1", "please run the tests", &settings());
            let helper: Arc<dyn HelperModel> = Arc::<Scripted>::clone(&model);
            advisor
                .begin_wake(
                    request(dir.path(), helper, EngineConfig::default()),
                    false,
                    SessionRead::default,
                )
                .expect("a wake")
                .await;
            assert_eq!(model.turns(), 1);
        }
        advisor.on_prompt("s1", "please run the tests", &settings());
        assert!(
            advisor.wake_due("s1"),
            "a skipped wake leaves nothing running"
        );
    }

    #[tokio::test]
    async fn a_note_the_session_already_shows_cannot_be_nudged() {
        let dir = tempfile::tempdir().expect("dir");
        let advisor = advisor(dir.path());
        commit_build_note(dir.path());
        let helper: Arc<dyn HelperModel> = Arc::new(Scripted::new(vec![calls(&[(
            NUDGE_TOOL,
            json!({"path": "notes/build.md", "hint": "The tests run through scripts/verify-local.sh."}),
        )])]));
        advisor.on_prompt("s1", "please run the tests", &settings());
        let read = || SessionRead {
            recent: vec![
                json!({"type": "message", "message": {"role": "assistant", "content": [
                    {"type": "toolCall", "name": "read", "arguments": {"path": "/repo/notes/build.md"}}
                ]}}),
            ],
            ..SessionRead::default()
        };
        advisor
            .begin_wake(
                request(dir.path(), helper, EngineConfig::default()),
                false,
                read,
            )
            .expect("a wake")
            .await;
        assert!(advisor.drain_for_prompt("s1").is_none());
    }

    #[test]
    fn a_mention_is_a_whole_path_ending() {
        let notes = [
            note("notes/build.md", "", ""),
            note("@app-1/notes/x.md", "", ""),
        ];
        let found = |text: &str| mentioned(&notes, &[json!({"content": [{"text": text}]})]);
        for text in [
            "see notes/build.md, then",
            "`/m/repo/notes/build.md`",
            "notes/build.md",
        ] {
            assert!(found(text).contains("notes/build.md"), "{text}");
        }
        assert!(found("- @app-1/notes/x.md: a hint").contains("@app-1/notes/x.md"));
        for text in [
            "notes/build.mdx",
            "notes/rebuild.md",
            "build.md",
            "mynotes/build.md",
        ] {
            assert!(found(text).is_empty(), "{text}");
        }
    }

    #[test]
    fn candidates_follow_the_newest_user_text_and_carry_an_excerpt() {
        let notes = [
            note("notes/build.md", "", "compile with the nightly toolchain"),
            note("notes/deploy.md", "", "kubernetes rollout steps"),
        ];
        let input = RecallInput {
            user_texts: vec!["kubernetes".to_owned(), "nightly".to_owned()],
            tool_texts: Vec::new(),
        };
        let top = candidates(&notes, &input, &BTreeSet::new(), 1);
        assert_eq!(top.len(), 1);
        assert_eq!(top[0].path, "notes/deploy.md");
        assert!(top[0].excerpt.contains("kubernetes rollout"));
    }

    #[test]
    fn two_nudging_wakes_silence_the_advisor_until_the_first_leaves_the_window() {
        let start = Instant::now();
        let mut state = SessionHelper::default();
        state.feed.push("event".to_owned());
        state.charge_cooldown(start);
        assert!(state.may_wake(start));
        state.charge_cooldown(start + Duration::from_secs(60));
        assert!(!state.may_wake(start + NUDGE_COOLDOWN_WINDOW - Duration::from_secs(1)));
        assert!(state.may_wake(start + NUDGE_COOLDOWN_WINDOW));
        state.charge_cooldown(start + NUDGE_COOLDOWN_WINDOW);
        assert!(!state.may_wake(start + NUDGE_COOLDOWN_WINDOW));
    }

    #[test]
    fn four_failures_start_a_doubling_backoff_capped_at_ten_minutes() {
        assert_eq!(backoff_after(3), None);
        assert_eq!(backoff_after(4), Some(Duration::from_secs(2)));
        assert_eq!(backoff_after(5), Some(Duration::from_secs(4)));
        assert_eq!(backoff_after(30), Some(Duration::from_secs(600)));
    }

    #[test]
    fn recent_activity_skips_hidden_entries() {
        let entries = vec![
            json!({"type": "message", "id": "1", "message": {"role": "user", "content": "run the tests"}}),
            json!({"type": "custom_message", "customType": crate::cards::KIBITZER_RECALL, "id": "2",
                "message": {"role": "user", "content": "hidden"}}),
        ];
        let lines = activity_lines(&entries);
        assert_eq!(lines, vec!["[user] run the tests".to_owned()]);
    }

    /// A history of `turns` rounds: a user prompt, an assistant reply that is only a tool call (no
    /// line), a tool result, a hidden recall message and a custom record; every fourth round the
    /// assistant also answers in text, and every fifth prompt is blank. Long strings become
    /// resident tokens in the form `keep` sees.
    fn activity_history(turns: usize) -> crate::engine_session::ResidentHistory {
        let long = "x".repeat(100);
        let hidden = crate::cards::KIBITZER_RECALL;
        let mut history = Vec::new();
        for turn in 0..turns {
            let prompt = if turn % 5 == 4 {
                "  ".to_owned()
            } else {
                format!("step {turn} {long}")
            };
            history.push(json!({"type": "message", "id": format!("u{turn}"),
                "message": {"role": "user", "content": prompt}}));
            history.push(json!({"type": "message", "id": format!("a{turn}"),
                "message": {"role": "assistant", "content": [
                    {"type": "toolCall", "id": "c", "name": "bash", "arguments": {"command": long}}]}}));
            history.push(json!({"type": "message", "id": format!("r{turn}"),
                "message": {"role": "toolResult", "content": [{"type": "text", "text": long}]}}));
            history.push(json!({"type": "custom_message", "customType": hidden,
                "id": format!("k{turn}"), "message": {"role": "user", "content": "hidden"}}));
            history.push(json!({"type": "custom", "customType": "other",
                "id": format!("c{turn}"), "data": {"text": long}}));
            if turn % 4 == 0 {
                history.push(json!({"type": "message", "id": format!("t{turn}"),
                    "message": {"role": "assistant", "content": [
                        {"type": "text", "text": format!("done {turn} {long}")}]}}));
            }
        }
        crate::engine_session::ResidentHistory::new(history)
    }

    #[test]
    fn activity_entries_give_the_newest_lines_of_the_whole_history() {
        use maho_ext_api::SessionManager;
        use std::sync::atomic::Ordering;
        for turns in [0, 3, 24, 60, 200] {
            let session = activity_history(turns);
            let all: Vec<Value> = session
                .get_entries()
                .into_iter()
                .map(crate::engine_session::entry_value)
                .collect();
            let old = activity_lines(&all);
            let new = activity_lines(&activity_entries(&session));
            assert_eq!(new, old[old.len().saturating_sub(ACTIVITY_MAX)..].to_vec());
            // The walk stops at the oldest of the newest `ACTIVITY_MAX` entries that make a line.
            let makes_line =
                |entry: &Value| !activity_lines(std::slice::from_ref(entry)).is_empty();
            let mut lines = 0;
            let candidates = all.iter().filter(|entry| is_activity_message(entry));
            let walked = all
                .iter()
                .rev()
                .filter(|entry| is_activity_message(entry))
                .take_while(|entry| {
                    let more = lines < ACTIVITY_MAX;
                    lines += usize::from(makes_line(entry));
                    more
                })
                .count();
            assert_eq!(session.materialized.load(Ordering::Relaxed), walked);
            if turns >= 60 {
                assert!(old.len() > ACTIVITY_MAX);
                assert_eq!(new.len(), ACTIVITY_MAX);
                assert!(walked < candidates.count());
            }
        }
    }

    #[test]
    fn a_refused_wake_reads_no_entries_and_an_admitted_one_reads_them_once() {
        let dir = tempfile::tempdir().expect("dir");
        let advisor = advisor(dir.path());
        let view = json!({"memory": {"recall": {"max_concurrent_wakes": 1}}});
        let config = EngineConfig::for_identity(&view, "proj-12345678");
        advisor.on_prompt("s1", "run the tests", &settings());
        let model: Arc<dyn HelperModel> = Arc::new(Scripted::new(Vec::new()));
        let reads = std::cell::Cell::new(0);
        let read = || {
            reads.set(reads.get() + 1);
            SessionRead::default()
        };
        let wake = |child| {
            advisor.begin_wake(
                request(dir.path(), Arc::clone(&model), config.clone()),
                child,
                read,
            )
        };
        assert!(wake(true).is_none());
        let held =
            crate::engine::take_slot(&advisor.slots_dir(), 1, "other-session").expect("slot");
        assert!(wake(false).is_none());
        assert_eq!(reads.get(), 0);
        drop(held);
        assert!(wake(false).is_some());
        assert_eq!(reads.get(), 1);
    }

    #[test]
    fn a_wake_skipped_for_want_of_a_slot_keeps_the_turns_allowance() {
        let dir = tempfile::tempdir().expect("dir");
        let advisor = advisor(dir.path());
        let view = json!({"memory": {"recall": {"max_concurrent_wakes": 1}}});
        let config = EngineConfig::for_identity(&view, "proj-12345678");
        advisor.on_prompt("s1", "run the tests", &settings());
        assert!(advisor.wake_due("s1"));
        assert!(!advisor.wake_due("s2"));
        let model: Arc<dyn HelperModel> = Arc::new(Scripted::new(Vec::new()));
        let held =
            crate::engine::take_slot(&advisor.slots_dir(), 1, "other-session").expect("slot");
        assert!(
            advisor
                .begin_wake(
                    request(dir.path(), Arc::clone(&model), config.clone()),
                    false,
                    SessionRead::default
                )
                .is_none()
        );
        drop(held);
        assert!(
            advisor
                .begin_wake(
                    request(dir.path(), model, config),
                    false,
                    SessionRead::default
                )
                .is_some()
        );
    }

    #[tokio::test]
    async fn an_accepted_nudge_stays_surfaced_across_a_compaction() {
        let dir = tempfile::tempdir().expect("dir");
        let advisor = advisor(dir.path());
        let store = commit_build_note(dir.path());
        advisor.on_prompt("s1", "please run the tests", &settings());
        let model: Arc<dyn HelperModel> = Arc::new(Scripted::new(vec![
            calls(&[(
                MEMORY_TOOL,
                json!({"operation": "search", "query": "verify-local tests"}),
            )]),
            calls(&[(
                NUDGE_TOOL,
                json!({"path": "notes/build.md", "hint": "The tests run through scripts/verify-local.sh."}),
            )]),
        ]));
        let wake = advisor
            .begin_wake(
                request(dir.path(), model, EngineConfig::default()),
                false,
                SessionRead::default,
            )
            .expect("a wake");
        let report = wake.await;
        assert!(report.gate.is_none());
        let notes = notes_of(&store, None);
        assert!(ledger_surfaced(&store, "s1", &notes).contains("notes/build.md"));
        assert!(ledger_surfaced(&store, "s2", &notes).is_empty());
        advisor.on_compact("s1");
        assert!(ledger_surfaced(&store, "s1", &notes).contains("notes/build.md"));
    }

    #[test]
    fn a_note_containing_a_forgotten_line_is_never_offered_to_the_helper() {
        let dir = tempfile::tempdir().expect("dir");
        let store = MemoryStore::new(dir.path(), "proj-12345678");
        store.open().expect("open");
        std::fs::create_dir_all(store.paths.repo.join("notes")).expect("notes");
        for (name, body) in [
            ("hosts", "We always say: Deploy to host A on Fridays.\n"),
            ("build", "Run the tests with scripts/verify-local.sh.\n"),
        ] {
            std::fs::write(
                store.paths.repo.join(format!("notes/{name}.md")),
                format!("---\ndescription: a note about {name}\n---\n{body}"),
            )
            .expect("note");
        }
        store
            .commit_paths(
                &["notes/hosts.md".to_owned(), "notes/build.md".to_owned()],
                "notes",
            )
            .expect("commit");
        crate::owner_requests::handle(
            crate::owner_requests::FORGET_REQUEST,
            &store,
            "owner",
            false,
            json!({"sourceId": "f1", "text": "Deploy to host A on Fridays."}),
        )
        .expect("forget");
        let keys: Vec<String> = unsuppressed_notes(&store, None)
            .into_iter()
            .map(|note| note.key)
            .collect();
        assert!(keys.contains(&"notes/build.md".to_owned()), "{keys:?}");
        assert!(!keys.contains(&"notes/hosts.md".to_owned()), "{keys:?}");
    }

    #[tokio::test]
    async fn expansion_terms_widen_a_search_only_when_the_setting_is_on() {
        let notes = vec![note(
            "notes/queue.md",
            "daemon worker notes",
            "the daemon worker restarts after a crash",
        )];
        let surfaced = BTreeSet::new();
        for (enabled, found) in [(true, true), (false, false)] {
            let view = json!({"memory": {"recall": {"query_expansion": enabled}}});
            let settings = Settings::from_config(&EngineConfig::for_identity(&view, "x"));
            let model = Scripted::new(vec![calls(&[(
                MEMORY_TOOL,
                json!({"operation": "search", "query": "service", "expand": ["daemon"]}),
            )])]);
            let mut conversation = Conversation::default();
            run_wake(
                &model,
                &mut conversation,
                Wake {
                    settings: &settings,
                    notes: &notes,
                    candidates: &[],
                    events: "[prompt] restart the service".to_owned(),
                    activity: &[],
                    surfaced: &surfaced,
                },
            )
            .await
            .expect("wake");
            let result = conversation
                .messages
                .iter()
                .find_map(|message| match message {
                    HelperMessage::ToolResult { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .expect("a search result");
            assert_eq!(
                result.contains("notes/queue.md"),
                found,
                "{enabled}: {result}"
            );
        }
    }
    /// A registry that knows `known` models, all with credentials.
    struct Catalog {
        known: Vec<String>,
    }

    fn model(provider: &str, id: &str) -> Model {
        serde_json::from_value(json!({
            "id": id, "name": id, "api": "openai-responses", "provider": provider,
            "baseUrl": "https://example.invalid", "reasoning": false, "input": ["text"],
            "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
            "contextWindow": 1000, "maxTokens": 100
        }))
        .expect("model")
    }

    impl ModelRegistry for Catalog {
        fn get_all(&self) -> Vec<Model> {
            Vec::new()
        }

        fn get_available(&self) -> Vec<Model> {
            Vec::new()
        }

        fn find(&self, provider: &str, id: &str) -> Option<Model> {
            let reference = format!("{provider}/{id}");
            self.known.contains(&reference).then(|| model(provider, id))
        }

        fn has_configured_auth(&self, _model: &Model) -> bool {
            true
        }

        fn get_api_key_for_provider<'a>(
            &'a self,
            _provider: &'a str,
        ) -> maho_ext_api::ExtensionFuture<'a, Option<String>> {
            Box::pin(async { Ok(None) })
        }
    }

    /// Given no category configuration, when the advisor resolves its model, then the built-in
    /// `quick` category's fast lane is used instead of the (expensive) session model.
    #[test]
    fn the_unconfigured_quick_category_resolves_through_the_built_in_fast_lane() {
        let config = EngineConfig::for_identity(&json!({"memory": {}}), "proj-12345678");
        let candidates = config.category_candidates("quick");
        let fast = candidates
            .last()
            .expect("the quick category has fast candidates");
        let catalog = Catalog {
            known: vec![fast.clone(), "big/opus".to_owned()],
        };
        let session = model("big", "opus");
        let picked = pick_model(&catalog, Some(&session), &config, "quick").expect("model");
        assert_eq!(format!("{}/{}", picked.provider, picked.id), *fast);
    }

    #[test]
    fn a_configured_category_model_comes_before_the_built_in_lane() {
        let view = json!({"categories": {"quick": {"model": "acme/small"}}});
        let config = EngineConfig::for_identity(&view, "proj-12345678");
        let mut known = config.category_candidates("quick");
        assert_eq!(known.first().map(String::as_str), Some("acme/small"));
        known.push("big/opus".to_owned());
        let catalog = Catalog { known };
        let picked =
            pick_model(&catalog, Some(&model("big", "opus")), &config, "quick").expect("model");
        assert_eq!(picked.id, "small");
    }

    #[test]
    fn without_a_usable_category_model_the_session_model_is_used() {
        let config = EngineConfig::for_identity(&json!({}), "proj-12345678");
        let catalog = Catalog { known: Vec::new() };
        let picked =
            pick_model(&catalog, Some(&model("big", "opus")), &config, "quick").expect("model");
        assert_eq!(picked.id, "opus");
        assert!(pick_model(&catalog, None, &config, "quick").is_err());
    }
}
