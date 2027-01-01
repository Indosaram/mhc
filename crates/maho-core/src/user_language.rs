//! Port of senpi `packages/coding-agent/src/core/user-language.ts`.
//!
//! The user's reply language, carried through long English stretches of context (omo#11527).
//!
//! A long session puts a lot of English between the user's last message and the next reply: tool
//! results, skill bodies, harness notices, and after a compaction an English summary in place of the
//! user's own turns. The model then answers in the language of the most recent context. Each request
//! therefore carries a short note naming the reply language after such a stretch: the language the
//! user explicitly asked for, else the non-Latin language they write in. The note is derived only
//! from the messages themselves, at fixed positions, so every request extends the previous one
//! unchanged and the provider's cache prefix stays valid.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{LazyLock, Mutex, PoisonError};

use regex::Regex;
use serde_json::{Value, json};

use crate::messages::{COMPACTION_SUMMARY_PREFIX, COMPACTION_SUMMARY_SUFFIX};
use crate::reply_language_reading::{
    ReplyLanguageReading, SCRIPT_LANGUAGE_NAMES, read_reply_language,
};
use crate::reply_language_request::{read_reply_language_request, requestable_language_names};
use crate::tool_result_user_words::{details_user_words, follower_message, tool_result_user_words};
use maho_agent::harness::messages::{
    CompactionSummaryMessage, CustomMessageContent, custom_agent_message_to_llm,
};
use maho_agent::types::{AgentMessage, CustomAgentMessage};
use maho_ai::types::{ContentBlock, Message, UserContent, UserMessage};
use maho_ai::utils::drop_failed_assistant_turns::drop_failed_assistant_turns_owned;
use std::borrow::Cow;

/// Harness text (tool output, notices, summaries) since the user's last message that earns a note.
pub const REPLY_LANGUAGE_NOTE_MIN_CHARS: usize = 4000;

/// The reply language and whether the user explicitly asked for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyLanguage {
    pub language: &'static str,
    pub requested: bool,
}

/// Every language name a note can carry; a note never carries any other text.
static REPLY_LANGUAGE_NAMES: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
    let mut names: Vec<&'static str> = SCRIPT_LANGUAGE_NAMES.to_vec();
    for name in requestable_language_names() {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names
});

const WRITTEN: &str = "the language of the user's messages";
const REQUESTED: &str = "the user asked for it";

pub fn reply_language_note(reply_language: &ReplyLanguage) -> String {
    let ReplyLanguage {
        language,
        requested,
    } = reply_language;
    let source = if *requested { REQUESTED } else { WRITTEN };
    format!(
        "Reply language: {language} ({source}). The text since the user's last message is tool output, files, notices or a summary; keep writing to the user in {language}."
    )
}

static NOTED_LANGUAGE: LazyLock<Regex> = LazyLock::new(|| {
    let names = REPLY_LANGUAGE_NAMES
        .iter()
        .map(|name| regex::escape(name))
        .collect::<Vec<_>>()
        .join("|");
    Regex::new(&format!(
        r"Reply language: ({names}) \(({}|{})\)",
        regex::escape(WRITTEN),
        regex::escape(REQUESTED)
    ))
    .expect("NOTED_LANGUAGE is a valid regex")
});

fn known_language(name: &str) -> Option<&'static str> {
    REPLY_LANGUAGE_NAMES
        .iter()
        .copied()
        .find(|known| *known == name)
}

#[derive(Debug, Clone, Default)]
struct ReplyLanguageState {
    requested: Option<&'static str>,
    written: Option<&'static str>,
}

#[derive(Debug, Clone)]
struct UserMessageReading {
    noted: Option<ReplyLanguage>,
    request: Option<&'static str>,
    reading: ReplyLanguageReading,
}

/// Session files are parsed without validation, so content may be missing or malformed.
fn text_of(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .map(|block| {
                block
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// Readings of user-message text, keyed by the text's hash and length.
// PERF-DIVERGENCE(senpi user-language.ts): upstream keeps each reading in a WeakMap keyed by the
// message object and revalidated by a content hash; JSON values have no identity here, so the
// reading (a pure function of the text) is cached by the text's hash and length, and the cache is
// dropped whole once it reaches `READING_CACHE_LIMIT` entries.
static READINGS: LazyLock<Mutex<HashMap<(u64, usize), UserMessageReading>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
const READING_CACHE_LIMIT: usize = 4096;

fn read_noted_language(text: &str) -> Option<ReplyLanguage> {
    if !text.contains("Reply language: ") {
        return None;
    }
    NOTED_LANGUAGE.captures(text).and_then(|captures| {
        Some(ReplyLanguage {
            language: known_language(captures.get(1)?.as_str())?,
            requested: captures.get(2).map(|source| source.as_str()) == Some(REQUESTED),
        })
    })
}

fn read_user_text(text: &str) -> UserMessageReading {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    let key = (hasher.finish(), text.len());
    if let Some(cached) = READINGS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&key)
    {
        return cached.clone();
    }
    let noted = read_noted_language(text);
    let reading = match noted {
        Some(noted) => UserMessageReading {
            noted: Some(noted),
            request: None,
            reading: ReplyLanguageReading::None,
        },
        None => UserMessageReading {
            noted: None,
            request: read_reply_language_request(text),
            reading: read_reply_language(text),
        },
    };
    let mut readings = READINGS.lock().unwrap_or_else(PoisonError::into_inner);
    if readings.len() >= READING_CACHE_LIMIT {
        readings.clear();
    }
    readings.insert(key, reading.clone());
    reading
}

fn advance(state: ReplyLanguageState, text: &str) -> ReplyLanguageState {
    let UserMessageReading {
        noted,
        request,
        reading,
    } = read_user_text(text);
    if let Some(noted) = noted {
        return if noted.requested {
            ReplyLanguageState {
                requested: Some(noted.language),
                ..state
            }
        } else {
            ReplyLanguageState {
                requested: None,
                written: Some(noted.language),
            }
        };
    }
    let written = match reading {
        ReplyLanguageReading::None => state.written,
        ReplyLanguageReading::Latin => None,
        ReplyLanguageReading::Language(language) => Some(language),
    };
    ReplyLanguageState {
        requested: request.or(state.requested),
        written,
    }
}

fn summary_state(summary: &Value) -> ReplyLanguageState {
    recorded_state(
        summary.get("userLanguage").and_then(Value::as_str),
        summary
            .get("userLanguageRequested")
            .and_then(Value::as_bool),
    )
}

/// The state a compaction summary's recorded reply language sets, from its JSON or typed fields. A
/// name outside `REPLY_LANGUAGE_NAMES` (a hand-edited or foreign session file) is rejected and sets no
/// language, so only a fixed name can ever reach the note the model reads.
fn recorded_state(language: Option<&str>, requested: Option<bool>) -> ReplyLanguageState {
    let Some(language) = language.and_then(known_language) else {
        return ReplyLanguageState::default();
    };
    if requested == Some(true) {
        ReplyLanguageState {
            requested: Some(language),
            written: None,
        }
    } else {
        ReplyLanguageState {
            requested: None,
            written: Some(language),
        }
    }
}

/// A reply language read back from a session file; only one of the fixed names is ever accepted.
pub fn recorded_reply_language(
    language: Option<&Value>,
    requested: Option<&Value>,
) -> Option<ReplyLanguage> {
    Some(ReplyLanguage {
        language: known_language(language?.as_str()?)?,
        requested: requested.and_then(Value::as_bool) == Some(true),
    })
}

fn current(state: &ReplyLanguageState) -> Option<ReplyLanguage> {
    if let Some(language) = state.requested {
        return Some(ReplyLanguage {
            language,
            requested: true,
        });
    }
    state.written.map(|language| ReplyLanguage {
        language,
        requested: false,
    })
}

fn role_of(message: &Value) -> &str {
    message
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

/// `text_of` borrowing when `content` is a plain JSON string.
fn text_cow<'a>(content: Option<&'a Value>) -> Cow<'a, str> {
    match content {
        Some(Value::String(text)) => Cow::Borrowed(text.as_str()),
        _ => Cow::Owned(text_of(content)),
    }
}

/// Legacy forward scan kept callable for tests and before/after benchmarks.
#[cfg(test)]
pub(crate) fn reply_language_of_forward<'a>(
    messages: impl IntoIterator<Item = &'a Value>,
) -> Option<ReplyLanguage> {
    let mut state = ReplyLanguageState::default();
    for message in messages {
        match role_of(message) {
            "user" => state = advance(state, &text_of(message.get("content"))),
            "compactionSummary" => state = summary_state(message),
            _ => {}
        }
    }
    current(&state)
}

/// The reply language a context establishes, oldest to newest: a compaction summary carries the
/// language of the turns it replaced, and each later user message advances it.
// PERF-DIVERGENCE(senpi user-language.ts): upstream scans forward from the oldest message and runs
// `read_reply_language` (regexes + `without_quoted_spans`) on every user turn. Because `advance`
// is last-writer-wins and `compactionSummary` resets state, walking newest-to-oldest stops at the
// first compaction summary, explicit directive, or non-requested note, and runs `read_reply_language`
// only until the newest prose-bearing user turn decides `written`. Output is identical.
pub fn reply_language_of<'a>(
    messages: impl IntoIterator<Item = &'a Value>,
) -> Option<ReplyLanguage> {
    let collected: Vec<&'a Value> = messages.into_iter().collect();
    reply_language_of_rev_with(collected.into_iter().rev(), None)
}

/// `reply_language_of` over resident (possibly tokenized) messages in reverse order, consulting
/// `store` so older user turns whose spilled string cannot hold a note or one-line directive are
/// never read from disk once `written` is decided.
pub(crate) fn reply_language_of_resident<'a>(
    messages: impl IntoIterator<Item = &'a Value>,
    store: &crate::session_resident_store::ResidentStringStore,
) -> Option<ReplyLanguage> {
    let collected: Vec<&'a Value> = messages.into_iter().collect();
    reply_language_of_rev_with(collected.into_iter().rev(), Some(store))
}

fn content_can_skip_older_user(
    content: Option<&Value>,
    store: &crate::session_resident_store::ResidentStringStore,
) -> bool {
    let check_str = |s: &str| -> bool {
        if let Some(id) = s.strip_prefix(crate::session_resident_store::RESIDENT_STRING_PREFIX) {
            store
                .string_meta(id)
                .is_some_and(|meta| !meta.may_have_reply_language_directive_or_note)
        } else {
            // Short inline string: only skippable if it is clearly not a note or directive.
            !s.contains("Reply language: ")
                && !s.contains('<')
                && !s.contains("```")
                && (s.trim().contains('\n') || s.trim().len() > 360)
        }
    };
    match content {
        Some(Value::String(text)) => check_str(text),
        Some(Value::Array(blocks)) => {
            // Only skip when at least one text block is a long non-directive/non-note resident
            // string and NO block can contain a note or directive; joining multiple blocks with
            // '\n' can never turn a >360-byte plain line into a <=120-char single line.
            let mut has_long = false;
            for block in blocks {
                if block.get("type").and_then(Value::as_str) != Some("text") {
                    continue;
                }
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    if let Some(id) =
                        text.strip_prefix(crate::session_resident_store::RESIDENT_STRING_PREFIX)
                    {
                        match store.string_meta(id) {
                            Some(meta) if !meta.may_have_reply_language_directive_or_note => {
                                has_long = true;
                            }
                            _ => return false,
                        }
                    } else if text.contains("Reply language: ")
                        || text.contains('<')
                        || text.contains("```")
                    {
                        return false;
                    }
                }
            }
            has_long
        }
        _ => false,
    }
}

fn reply_language_of_rev_with<'a>(
    messages: impl Iterator<Item = &'a Value>,
    resident_store: Option<&crate::session_resident_store::ResidentStringStore>,
) -> Option<ReplyLanguage> {
    // None = not yet decided; Some(None) = decided as Latin; Some(Some(lang)) = decided as lang.
    let mut written: Option<Option<&'static str>> = None;
    for message in messages {
        match role_of(message) {
            "compactionSummary" => {
                let state = summary_state(message);
                if let Some(language) = state.requested {
                    return Some(ReplyLanguage {
                        language,
                        requested: true,
                    });
                }
                if written.is_none() {
                    written = Some(state.written);
                }
                break;
            }
            "user" => {
                let content = message.get("content");
                if written.is_some()
                    && let Some(store) = resident_store
                    && content_can_skip_older_user(content, store)
                {
                    continue;
                }
                let materialized;
                let text = match resident_store {
                    Some(store)
                        if content.is_some_and(
                            crate::session_resident_store::contains_resident_token,
                        ) =>
                    {
                        materialized = store.materialize(content.unwrap_or(&Value::Null));
                        Cow::Owned(text_of(Some(&materialized)))
                    }
                    _ => text_cow(content),
                };
                if let Some(noted) = read_noted_language(&text) {
                    if noted.requested {
                        return Some(noted);
                    }
                    if written.is_none() {
                        written = Some(Some(noted.language));
                    }
                    break;
                }
                if let Some(request) = read_reply_language_request(&text) {
                    return Some(ReplyLanguage {
                        language: request,
                        requested: true,
                    });
                }
                if written.is_none() {
                    match read_reply_language(&text) {
                        ReplyLanguageReading::None => {}
                        ReplyLanguageReading::Latin => written = Some(None),
                        ReplyLanguageReading::Language(language) => written = Some(Some(language)),
                    }
                }
            }
            _ => {}
        }
    }
    written.flatten().map(|language| ReplyLanguage {
        language,
        requested: false,
    })
}

/// What the note pass reads from one message, from its JSON or its typed form alike, so the typed
/// transport conversion inserts exactly the notes the JSON `convert_to_llm` does.
enum NoteView<'a> {
    User(Cow<'a, str>),
    CompactionSummary(ReplyLanguageState),
    ToolResult { user_words: bool, harness: usize },
    Assistant,
    Other { harness: usize },
}

fn harness_text_length(message: &Value) -> usize {
    match role_of(message) {
        "toolResult" | "custom" => utf16_len(&text_of(message.get("content"))),
        "bashExecution" => {
            if message.get("excludeFromContext").and_then(Value::as_bool) == Some(true) {
                0
            } else {
                utf16_len(&text_of(message.get("command")))
                    + utf16_len(&text_of(message.get("output")))
            }
        }
        "branchSummary" => utf16_len(&text_of(message.get("summary"))),
        _ => 0,
    }
}

fn json_view(message: &Value) -> NoteView<'static> {
    match role_of(message) {
        "user" => NoteView::User(Cow::Owned(text_of(message.get("content")))),
        "compactionSummary" => NoteView::CompactionSummary(summary_state(message)),
        "toolResult" if !tool_result_user_words(message).is_empty() => NoteView::ToolResult {
            user_words: true,
            harness: 0,
        },
        "toolResult" => NoteView::ToolResult {
            user_words: false,
            harness: harness_text_length(message),
        },
        "assistant" => NoteView::Assistant,
        _ => NoteView::Other {
            harness: harness_text_length(message),
        },
    }
}

/// `text_of` over typed content blocks: each block's text (none for a non-text block), joined by newlines.
fn blocks_text(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .map(|block| match block {
            ContentBlock::Text(text) => text.text.as_str(),
            _ => "",
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `utf16_len(&blocks_text(blocks))` without joining the text.
fn blocks_utf16_len(blocks: &[ContentBlock]) -> usize {
    let texts: usize = blocks
        .iter()
        .map(|block| match block {
            ContentBlock::Text(text) => utf16_len(&text.text),
            _ => 0,
        })
        .sum();
    texts + blocks.len().saturating_sub(1)
}

fn typed_view(message: &AgentMessage) -> NoteView<'_> {
    match message {
        AgentMessage::Llm(Message::User(user)) => NoteView::User(match &user.content {
            UserContent::Text(text) => Cow::Borrowed(text.as_str()),
            UserContent::Blocks(blocks) => Cow::Owned(blocks_text(blocks)),
        }),
        AgentMessage::Llm(Message::Assistant(_)) => NoteView::Assistant,
        AgentMessage::Llm(Message::ToolResult(result)) => {
            if details_user_words(result.details.as_ref()).is_empty() {
                NoteView::ToolResult {
                    user_words: false,
                    harness: blocks_utf16_len(&result.content),
                }
            } else {
                NoteView::ToolResult {
                    user_words: true,
                    harness: 0,
                }
            }
        }
        AgentMessage::Llm(_) => NoteView::Other { harness: 0 },
        AgentMessage::Custom(CustomAgentMessage::Custom(custom)) => NoteView::Other {
            harness: match &custom.content {
                CustomMessageContent::Text(text) => utf16_len(text),
                CustomMessageContent::Blocks(blocks) => blocks_utf16_len(blocks),
            },
        },
        AgentMessage::Custom(CustomAgentMessage::BashExecution(bash)) => NoteView::Other {
            harness: if bash.exclude_from_context == Some(true) {
                0
            } else {
                utf16_len(&bash.command) + utf16_len(&bash.output)
            },
        },
        AgentMessage::Custom(CustomAgentMessage::BranchSummary(branch)) => NoteView::Other {
            harness: utf16_len(&branch.summary),
        },
        AgentMessage::Custom(CustomAgentMessage::CompactionSummary(summary)) => {
            NoteView::CompactionSummary(recorded_state(
                summary.user_language.as_deref(),
                summary.user_language_requested,
            ))
        }
    }
}

/// The positions a reply-language note follows, each with the language it names. A note follows a
/// tool-result run that the next assistant message (or the end) follows, once harness text since
/// the user's last message reaches the threshold. The user's own message resets the count. A run
/// that carries words the user typed into a tool's answer gets no note: those words already follow
/// the run as a user message (senpi#2920), and a second user message right after them would break
/// strict alternation (senpi#2118). A compaction summary names the language in its own text block
/// instead (`convert_to_llm`).
fn note_positions(views: &[NoteView<'_>]) -> Vec<(usize, ReplyLanguage)> {
    let mut state = ReplyLanguageState::default();
    let mut pending = 0usize;
    let mut run_has_user_words = false;
    let mut positions = Vec::new();
    for (index, view) in views.iter().enumerate() {
        if !matches!(view, NoteView::ToolResult { .. }) {
            run_has_user_words = false;
        }
        let harness = match view {
            NoteView::User(text) => {
                state = advance(state, text);
                pending = 0;
                continue;
            }
            NoteView::CompactionSummary(summary) => {
                state = summary.clone();
                pending = 0;
                continue;
            }
            NoteView::ToolResult {
                user_words: true, ..
            } => {
                run_has_user_words = true;
                pending = 0;
                continue;
            }
            NoteView::ToolResult { harness, .. } | NoteView::Other { harness } => *harness,
            NoteView::Assistant => 0,
        };
        pending += harness;
        let next_is_assistant_or_end = views
            .get(index + 1)
            .is_none_or(|next| matches!(next, NoteView::Assistant));
        if let (NoteView::ToolResult { .. }, Some(language)) = (view, current(&state))
            && !run_has_user_words
            && pending >= REPLY_LANGUAGE_NOTE_MIN_CHARS
            && next_is_assistant_or_end
        {
            positions.push((index, language));
            pending = 0;
        }
    }
    positions
}

/// Inserts each reply-language note `note_positions` finds after the tool result it follows.
pub fn insert_reply_language_notes(messages: Vec<Value>) -> Vec<Value> {
    let views: Vec<NoteView> = messages.iter().map(json_view).collect();
    let positions = note_positions(&views);
    if positions.is_empty() {
        return messages;
    }
    let mut notes = positions.into_iter().peekable();
    let mut result = Vec::with_capacity(messages.len() + notes.len());
    for (index, message) in messages.into_iter().enumerate() {
        let note = notes
            .next_if(|(position, _)| *position == index)
            .map(|(_, language)| {
                // The note belongs to the results it follows, like the words a user types into a tool's answer.
                follower_message(
                    vec![json!({"type": "text", "text": reply_language_note(&language)})],
                    &message,
                )
            });
        result.push(message);
        result.extend(note);
    }
    result
}

/// The user turn `convert_to_llm` makes of a compaction summary that recorded a reply language:
/// the wrapped summary, then the note naming the language (omo#11527).
fn noted_summary(summary: &CompactionSummaryMessage) -> Option<Message> {
    let language = summary.user_language.as_deref().and_then(known_language)?;
    let note = reply_language_note(&ReplyLanguage {
        language,
        requested: summary.user_language_requested == Some(true),
    });
    Some(Message::User(UserMessage {
        details: None,
        content: UserContent::Blocks(vec![ContentBlock::text(format!(
            "{COMPACTION_SUMMARY_PREFIX}{}{COMPACTION_SUMMARY_SUFFIX}\n\n{note}",
            summary.summary
        ))]),
        timestamp: summary.timestamp,
    }))
}

/// What the typed conversion changes for the reply language: the notes after tool output and the
/// compaction summaries that name a recorded language, by message index.
pub struct ReplyLanguageEdits {
    notes: Vec<(usize, ReplyLanguage)>,
    summaries: Vec<(usize, Message)>,
}

/// The reply-language edits `insert_reply_language_notes` and `convert_to_llm` make to the JSON
/// of `messages`, read from the typed messages; `None` when there are none, so the caller runs the
/// harness conversion untouched.
pub fn reply_language_edits(messages: &[AgentMessage]) -> Option<ReplyLanguageEdits> {
    let views: Vec<NoteView<'_>> = messages.iter().map(typed_view).collect();
    let notes = note_positions(&views);
    let summaries: Vec<(usize, Message)> = messages
        .iter()
        .enumerate()
        .filter_map(|(index, message)| match message {
            AgentMessage::Custom(CustomAgentMessage::CompactionSummary(summary)) => {
                noted_summary(summary).map(|noted| (index, noted))
            }
            _ => None,
        })
        .collect();
    (!notes.is_empty() || !summaries.is_empty()).then_some(ReplyLanguageEdits { notes, summaries })
}

/// The harness `convert_to_llm` with `edits` applied, over owned or borrowed messages: each message
/// is projected (or moved) once, a noted summary replaces its plain projection, and each note
/// follows the tool result it was placed after, before the failed-turn filter, as in the JSON path.
// PERF-DIVERGENCE(senpi coding-agent messages.ts): upstream maps the message objects; the port
// projects each typed message once instead of copying the transcript to insert the notes first.
pub fn convert_to_llm_with_reply_language<'a>(
    messages: impl IntoIterator<Item = Cow<'a, AgentMessage>>,
    edits: ReplyLanguageEdits,
) -> Vec<Message> {
    let mut notes = edits.notes.into_iter().peekable();
    let mut summaries = edits.summaries.into_iter().peekable();
    let mut converted = Vec::new();
    for (index, message) in messages.into_iter().enumerate() {
        let timestamp = match &*message {
            AgentMessage::Llm(Message::ToolResult(tool_result)) => tool_result.timestamp,
            _ => 0,
        };
        let projected = match summaries.next_if(|(position, _)| *position == index) {
            Some((_, noted)) => Some(noted),
            None => agent_message_to_llm(message),
        };
        converted.extend(projected);
        if let Some((_, language)) = notes.next_if(|(position, _)| *position == index) {
            // A typed tool result carries no request-local provenance, so its note is a plain user turn.
            converted.push(Message::User(UserMessage {
                details: None,
                content: UserContent::Blocks(vec![ContentBlock::text(reply_language_note(
                    &language,
                ))]),
                timestamp,
            }));
        }
    }
    drop_failed_assistant_turns_owned(converted)
}

/// One message's projection in the harness `convert_to_llm`: `None` for an excluded bash run.
fn agent_message_to_llm(message: Cow<'_, AgentMessage>) -> Option<Message> {
    match message {
        Cow::Owned(AgentMessage::Llm(message)) => Some(message),
        Cow::Borrowed(AgentMessage::Llm(message)) => Some(message.clone()),
        Cow::Owned(AgentMessage::Custom(custom)) => custom_to_llm(&custom),
        Cow::Borrowed(AgentMessage::Custom(custom)) => custom_to_llm(custom),
    }
}

fn custom_to_llm(custom: &CustomAgentMessage) -> Option<Message> {
    match custom {
        CustomAgentMessage::BashExecution(bash) if bash.exclude_from_context == Some(true) => None,
        custom => Some(custom_agent_message_to_llm(custom)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(text: &str) -> Value {
        json!({"role": "user", "content": [{"type": "text", "text": text}], "timestamp": 1})
    }

    fn tool_result(text: &str) -> Value {
        json!({"role": "toolResult", "toolCallId": "c", "toolName": "read", "content": [{"type": "text", "text": text}], "isError": false, "timestamp": 2})
    }

    fn assistant() -> Value {
        json!({"role": "assistant", "content": [], "timestamp": 3})
    }

    #[test]
    fn korean_user_text_sets_the_reply_language_and_an_explicit_request_outranks_it() {
        let written = reply_language_of(&[user("이 함수 좀 고쳐줘")]);
        assert_eq!(
            written,
            Some(ReplyLanguage {
                language: "Korean",
                requested: false
            })
        );
        let requested = reply_language_of(&[user("이 함수 좀 고쳐줘"), user("영어로 답해줘")]);
        assert_eq!(
            requested,
            Some(ReplyLanguage {
                language: "English",
                requested: true
            })
        );
        assert_eq!(reply_language_of(&[user("fix this function")]), None);
    }

    #[test]
    fn a_long_tool_output_before_the_reply_earns_one_note() {
        let long = "x".repeat(REPLY_LANGUAGE_NOTE_MIN_CHARS);
        let messages = vec![user("이 함수 좀 고쳐줘"), tool_result(&long), assistant()];
        let noted = insert_reply_language_notes(messages);
        assert_eq!(noted.len(), 4);
        assert_eq!(noted[2]["role"], "user");
        let note = noted[2]["content"][0]["text"].as_str().unwrap_or_default();
        assert!(note.starts_with("Reply language: Korean (the language of the user's messages)."));
        assert_eq!(
            reply_language_of(&noted),
            Some(ReplyLanguage {
                language: "Korean",
                requested: false
            })
        );
        let short = insert_reply_language_notes(vec![
            user("이 함수 좀 고쳐줘"),
            tool_result("short"),
            assistant(),
        ]);
        assert_eq!(short.len(), 3);
    }

    #[test]
    fn a_summary_carries_the_recorded_language() {
        let summary = json!({"role": "compactionSummary", "summary": "s", "tokensBefore": 1, "timestamp": 0, "userLanguage": "Korean"});
        assert_eq!(
            reply_language_of(&[summary]),
            Some(ReplyLanguage {
                language: "Korean",
                requested: false
            })
        );
        assert_eq!(recorded_reply_language(Some(&json!("Klingon")), None), None);
    }

    #[test]
    fn reverse_and_resident_scans_match_forward_scan() {
        let dir = tempfile::tempdir().expect("tempdir");
        let blobs = dir.path().join("blobs").to_string_lossy().into_owned();
        let store = crate::session_resident_store::ResidentStringStore::new(
            crate::session_resident_store::ResidentStringStoreOptions {
                max_bytes: Some(4 * 1024),
                blobs_dir: Some(std::sync::Arc::new(move || Some(blobs.clone()))),
            },
        );
        let long_en = "This is a long English paragraph for testing. ".repeat(80);
        let long_ko = "이것은 테스트를 위한 긴 한국어 문단입니다. ".repeat(60);
        let padded_directive = format!(
            "{}Please reply in Japanese{}",
            " ".repeat(1100),
            " ".repeat(200)
        );

        let cases: Vec<Vec<Value>> = vec![
            vec![user(&long_en), user(&long_ko), user(&long_en)],
            vec![user(&padded_directive), user(&long_en), user(&long_en)],
            vec![
                user(&long_ko),
                json!({"role": "compactionSummary", "summary": "s", "tokensBefore": 1, "timestamp": 0, "userLanguage": "Japanese", "userLanguageRequested": true}),
                user(&long_en),
            ],
            vec![
                user("Reply language: Korean (explicitly requested by the user)."),
                user(&long_en),
            ],
            vec![
                user("Reply language: Korean (the language of the user's messages)."),
                user(&long_en),
            ],
        ];

        for case in cases {
            let expected = reply_language_of_forward(&case);
            assert_eq!(reply_language_of(&case), expected);
            let mut resident: Vec<Value> = case.clone();
            for msg in &mut resident {
                store.externalize_in_place_with_min(
                    msg,
                    crate::session_resident_store::SMALLEST_RESIDENT_STRING_BYTES,
                );
            }
            store.spill_resident();
            assert_eq!(reply_language_of_resident(&resident, &store), expected);
        }
    }

    #[test]
    fn benchmark_reply_language_before_vs_after() {
        let dir = tempfile::tempdir().expect("tempdir");
        let blobs = dir.path().join("blobs").to_string_lossy().into_owned();
        let store = crate::session_resident_store::ResidentStringStore::new(
            crate::session_resident_store::ResidentStringStoreOptions {
                max_bytes: Some(64 * 1024),
                blobs_dir: Some(std::sync::Arc::new(move || Some(blobs.clone()))),
            },
        );
        let messages: Vec<Value> = (0..1000)
            .map(|i| {
                user(&format!(
                    "Turn {i}: {}",
                    "detailed session discussion text without directives ".repeat(40)
                ))
            })
            .collect();
        let mut resident = messages.clone();
        for msg in &mut resident {
            store.externalize_in_place_with_min(
                msg,
                crate::session_resident_store::SMALLEST_RESIDENT_STRING_BYTES,
            );
        }
        store.spill_resident();

        let t0 = std::time::Instant::now();
        let before = reply_language_of_forward(&messages);
        let before_us = t0.elapsed().as_micros();

        let t1 = std::time::Instant::now();
        let after = reply_language_of_resident(&resident, &store);
        let after_us = t1.elapsed().as_micros();

        assert_eq!(before, after);
        assert!(
            after_us <= before_us + 50_000,
            "before={before_us}us after={after_us}us"
        );
    }
}
