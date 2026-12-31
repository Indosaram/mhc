//! Port of senpi packages/coding-agent/src/core/messages.ts.
//!
//! Session messages are unvalidated JSON on disk, so this module keeps the TS runtime's untyped
//! shape: messages are serde_json::Value objects and unknown fields survive every transformation.
//! The typed maho_ai::types::Message conversion happens at the provider boundary;
//! `convert_agent_messages_for_transport` runs the same transport conversion on typed messages.

use maho_agent::types::{AgentMessage, CustomAgentMessage};
use maho_ai::types::{AssistantMessage, ContentBlock, Message, Usage, UserContent, UserMessage};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

pub const COMPACTION_SUMMARY_PREFIX: &str = "The conversation history before this point was compacted into the following summary:\n\n<summary>\n";
pub const COMPACTION_SUMMARY_SUFFIX: &str = "\n</summary>";
pub const BRANCH_SUMMARY_PREFIX: &str =
    "The following is a summary of a branch that this conversation came back from:\n\n<summary>\n";
pub const BRANCH_SUMMARY_SUFFIX: &str = "</summary>";
pub const GOAL_CONTINUATION_MESSAGE_TYPE: &str = "goal-continuation";

pub const TRANSPORT_IMAGE_BUDGET_BYTES: usize = 24 * 1024 * 1024;
pub const IMAGE_ELISION_PLACEHOLDER: &str = "[Image elided: an older image was removed to keep the request within the provider's size limit. Re-read the source file if you need to view it again.]";
pub const BLOCKED_IMAGE_PLACEHOLDER: &str = "Image reading is disabled.";

const BACKTICK: char = '\u{60}';

pub fn is_context_excluded_custom_message(_custom_type: &str) -> bool {
    false
}

pub fn filter_context_excluded_messages(messages: Vec<Value>) -> Vec<Value> {
    messages
}

fn backticks(count: usize) -> String {
    std::iter::repeat_n(BACKTICK, count).collect()
}

pub fn bash_execution_to_text(msg: &Value) -> String {
    let command = msg
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut text = format!("Ran {t}{command}{t}\n", t = BACKTICK);
    let output = msg
        .get("output")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !output.is_empty() {
        text.push_str(&format!("{f}\n{output}\n{f}", f = backticks(3)));
    } else {
        text.push_str("(no output)");
    }
    if msg.get("cancelled").and_then(Value::as_bool) == Some(true) {
        text.push_str("\n\n(command cancelled)");
    } else if let Some(exit_code) = msg.get("exitCode").and_then(Value::as_i64)
        && exit_code != 0
    {
        text.push_str(&format!("\n\nCommand exited with code {exit_code}"));
    }
    if msg.get("truncated").and_then(Value::as_bool) == Some(true)
        && let Some(path) = msg.get("fullOutputPath").and_then(Value::as_str)
    {
        text.push_str(&format!("\n\n[Output truncated. Full output: {path}]"));
    }
    text
}

pub fn create_branch_summary_message(summary: &str, from_id: &str, timestamp: &str) -> Value {
    json!({
        "role": "branchSummary",
        "summary": summary,
        "fromId": from_id,
        "timestamp": parse_timestamp(timestamp),
    })
}

pub fn create_compaction_summary_message(
    summary: &str,
    tokens_before: i64,
    timestamp: &str,
    details: Option<Value>,
) -> Value {
    let mut message = Map::new();
    message.insert("role".to_owned(), Value::from("compactionSummary"));
    message.insert("summary".to_owned(), Value::from(summary));
    message.insert("tokensBefore".to_owned(), Value::from(tokens_before));
    if let Some(details) = details {
        message.insert("details".to_owned(), details);
    }
    message.insert(
        "timestamp".to_owned(),
        Value::from(parse_timestamp(timestamp)),
    );
    Value::Object(message)
}

pub fn create_custom_message(
    custom_type: &str,
    content: Value,
    display: bool,
    details: Option<Value>,
    timestamp: &str,
) -> Value {
    let mut message = Map::new();
    message.insert("role".to_owned(), Value::from("custom"));
    message.insert("customType".to_owned(), Value::from(custom_type));
    message.insert("content".to_owned(), content);
    message.insert("display".to_owned(), Value::from(display));
    if let Some(details) = details {
        message.insert("details".to_owned(), details);
    }
    message.insert(
        "timestamp".to_owned(),
        Value::from(parse_timestamp(timestamp)),
    );
    Value::Object(message)
}

fn parse_timestamp(timestamp: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(timestamp)
        .map(|value| value.timestamp_millis())
        .unwrap_or(0)
}

fn text_block(text: String) -> Value {
    json!({ "type": "text", "text": text })
}

fn user_message(content: Vec<Value>, timestamp: Option<i64>) -> Value {
    let mut message = Map::new();
    message.insert("role".to_owned(), Value::from("user"));
    message.insert("content".to_owned(), Value::Array(content));
    if let Some(timestamp) = timestamp {
        message.insert("timestamp".to_owned(), Value::from(timestamp));
    }
    Value::Object(message)
}

/// copyContextProvenance: carry the request-local provenance across the role projection.
fn with_context_provenance(source: &Value, target: Value) -> Value {
    match target {
        Value::Object(target) => Value::Object(
            maho_ai::context_provenance::copy_context_provenance(source, target),
        ),
        other => other,
    }
}

// PERF-DIVERGENCE(senpi coding-agent messages.ts): convertToLlm maps the input array, sharing passthrough message objects; we take the history by value and move passthrough messages and custom content blocks into the output instead of deep-copying them.
pub fn convert_to_llm(messages: Vec<Value>) -> Vec<Value> {
    // omo#11527: a reply-language note follows long stretches of tool output.
    let messages = crate::user_language::insert_reply_language_notes(messages);
    let mut converted: Vec<Value> = Vec::with_capacity(messages.len());
    for mut message in messages {
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let timestamp = message.get("timestamp").and_then(Value::as_i64);
        match role {
            "bashExecution" => {
                if message.get("excludeFromContext").and_then(Value::as_bool) == Some(true) {
                    continue;
                }
                converted.push(with_context_provenance(
                    &message,
                    user_message(
                        vec![text_block(bash_execution_to_text(&message))],
                        timestamp,
                    ),
                ));
            }
            "custom" => {
                let custom_type = message
                    .get("customType")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if is_context_excluded_custom_message(custom_type) {
                    continue;
                }
                let content = match message.get_mut("content").map(Value::take) {
                    Some(Value::String(text)) => vec![text_block(text)],
                    Some(Value::Array(blocks)) => blocks,
                    _ => Vec::new(),
                };
                let mut user = user_message(content, timestamp);
                if let Some(details) = maho_agent::harness::repeated_text::repeatable_text_details(
                    message.get("details"),
                ) {
                    user["details"] = details;
                }
                converted.push(with_context_provenance(&message, user));
            }
            "branchSummary" => {
                let summary = message
                    .get("summary")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                converted.push(with_context_provenance(
                    &message,
                    user_message(
                        vec![text_block(format!(
                            "{BRANCH_SUMMARY_PREFIX}{summary}{BRANCH_SUMMARY_SUFFIX}"
                        ))],
                        timestamp,
                    ),
                ));
            }
            "compactionSummary" => {
                let summary = message
                    .get("summary")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                // The summary replaces the user's own turns, so it names their reply language (omo#11527).
                let note = crate::user_language::recorded_reply_language(
                    message.get("userLanguage"),
                    message.get("userLanguageRequested"),
                )
                .map(|language| {
                    format!(
                        "\n\n{}",
                        crate::user_language::reply_language_note(&language)
                    )
                })
                .unwrap_or_default();
                converted.push(with_context_provenance(
                    &message,
                    user_message(
                        vec![text_block(format!(
                            "{COMPACTION_SUMMARY_PREFIX}{summary}{COMPACTION_SUMMARY_SUFFIX}{note}"
                        ))],
                        timestamp,
                    ),
                ));
            }
            _ => converted.push(message),
        }
    }
    drop_failed_assistant_turns(converted)
}

pub fn is_failed_stop(stop_reason: Option<&str>) -> bool {
    matches!(stop_reason, Some("error") | Some("aborted"))
}

pub fn drop_failed_assistant_turns(messages: Vec<Value>) -> Vec<Value> {
    let mut kept_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut failed_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    for message in &messages {
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let target = if is_failed_stop(message.get("stopReason").and_then(Value::as_str)) {
            &mut failed_ids
        } else {
            &mut kept_ids
        };
        if let Some(Value::Array(blocks)) = message.get("content") {
            for block in blocks {
                if block.get("type").and_then(Value::as_str) == Some("toolCall")
                    && let Some(id) = block.get("id").and_then(Value::as_str)
                {
                    target.insert(id.to_owned());
                }
            }
        }
    }
    for id in &kept_ids {
        failed_ids.remove(id);
    }
    messages
        .into_iter()
        .filter(
            |message| match message.get("role").and_then(Value::as_str) {
                Some("assistant") => {
                    !is_failed_stop(message.get("stopReason").and_then(Value::as_str))
                }
                Some("toolResult") => message
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .map(|id| !failed_ids.contains(id))
                    .unwrap_or(true),
                _ => true,
            },
        )
        .collect()
}

#[derive(Debug, Clone, Default)]
pub struct ElideOldImagesOptions {
    pub budget_bytes: Option<usize>,
    pub always_keep_newest: Option<usize>,
    pub max_historical_images: Option<usize>,
}

#[derive(Debug, Clone, Default)]
pub struct TransportConvertOptions {
    pub elide: ElideOldImagesOptions,
    pub block_images: bool,
}

pub fn dedupe_consecutive_placeholder(content: &[Value], placeholder: &str) -> Vec<Value> {
    let is_placeholder = |block: &Value| {
        block.get("type").and_then(Value::as_str) == Some("text")
            && block
                .get("text")
                .and_then(Value::as_str)
                .is_some_and(|text| text.starts_with(placeholder))
    };
    let mut out: Vec<Value> = Vec::with_capacity(content.len());
    for block in content {
        let is_duplicate = is_placeholder(block) && out.last().map(is_placeholder) == Some(true);
        if !is_duplicate {
            out.push(block.clone());
        }
    }
    out
}

const IMAGE_ID_LENGTH: usize = 12;

fn image_content_id(data: &str) -> String {
    hex::encode(Sha256::digest(data.as_bytes()))[..IMAGE_ID_LENGTH].to_owned()
}

fn elision_placeholder_text(ids: &[String]) -> String {
    let label = if ids.len() == 1 { "id" } else { "ids" };
    format!(
        "{IMAGE_ELISION_PLACEHOLDER} (image {label}: {})",
        ids.join(", ")
    )
}

fn elision_placeholder(ids: &[String]) -> Value {
    text_block(elision_placeholder_text(ids))
}

pub fn replace_elided_images(content: &[Value], is_elided: impl Fn(usize) -> bool) -> Vec<Value> {
    let mut replaced = Vec::with_capacity(content.len());
    let mut pending = Vec::new();
    for (index, block) in content.iter().enumerate() {
        if block_is_image(block) && is_elided(index) {
            if let Some(data) = block.get("data").and_then(Value::as_str) {
                pending.push(image_content_id(data));
            }
            continue;
        }
        if !pending.is_empty() {
            replaced.push(elision_placeholder(&pending));
            pending.clear();
        }
        replaced.push(block.clone());
    }
    if !pending.is_empty() {
        replaced.push(elision_placeholder(&pending));
    }
    replaced
}

fn block_is_image(block: &Value) -> bool {
    block.get("type").and_then(Value::as_str) == Some("image")
}

fn block_data_len(block: &Value) -> usize {
    block
        .get("data")
        .and_then(Value::as_str)
        .map(|data| data.len())
        .unwrap_or(0)
}

fn value_is_assistant(message: &Value) -> bool {
    message.get("role").and_then(Value::as_str) == Some("assistant")
}

/// Content array of a user or tool-result message: the blocks the image policy may replace.
fn value_image_content(message: &Value) -> Option<&[Value]> {
    let role = message.get("role").and_then(Value::as_str);
    if role != Some("user") && role != Some("toolResult") {
        return None;
    }
    match message.get("content") {
        Some(Value::Array(content)) => Some(content.as_slice()),
        _ => None,
    }
}

fn value_image_len(block: &Value) -> Option<usize> {
    block_is_image(block).then(|| block_data_len(block))
}

/// The (message index, block index) pairs `elideOldImages` replaces, shared by the JSON and the
/// typed transport conversion. `image_content` yields the content array of a user or tool-result
/// message and `image_len` the payload length of an image block (None for any other block).
fn select_elided_images<M, B>(
    messages: &[M],
    is_assistant: fn(&M) -> bool,
    image_content: fn(&M) -> Option<&[B]>,
    image_len: fn(&B) -> Option<usize>,
    options: &ElideOldImagesOptions,
) -> std::collections::HashSet<(usize, usize)> {
    let budget_bytes = options.budget_bytes.unwrap_or(TRANSPORT_IMAGE_BUDGET_BYTES);
    let always_keep_newest = options.always_keep_newest.unwrap_or(1);
    let max_historical_images = options.max_historical_images;
    let limit_history = max_historical_images.is_some();
    let last_assistant_index = messages
        .iter()
        .rposition(is_assistant)
        .map(|index| index as i64)
        .unwrap_or(-1);

    let mut to_elide: std::collections::HashSet<(usize, usize)> = std::collections::HashSet::new();
    let mut kept_images = 0usize;
    let mut kept_historical_images = 0usize;
    let mut image_bytes = 0usize;
    let mut cutoff_reached = false;

    for message_index in (0..messages.len()).rev() {
        let Some(content) = image_content(&messages[message_index]) else {
            continue;
        };
        for block_index in (0..content.len()).rev() {
            let Some(bytes) = image_len(&content[block_index]) else {
                continue;
            };
            let is_current_turn = limit_history && (message_index as i64) > last_assistant_index;
            let is_protected_history = limit_history
                && !is_current_turn
                && max_historical_images
                    .map(|limit| kept_historical_images < limit)
                    .unwrap_or(false);
            let exceeds_history_limit = limit_history && !is_current_turn && !is_protected_history;

            if exceeds_history_limit
                || (cutoff_reached && !is_current_turn && !is_protected_history)
            {
                to_elide.insert((message_index, block_index));
                continue;
            }
            if is_current_turn
                || is_protected_history
                || kept_images < always_keep_newest
                || image_bytes + bytes <= budget_bytes
            {
                kept_images += 1;
                if !is_current_turn {
                    kept_historical_images += 1;
                }
                image_bytes += bytes;
                continue;
            }
            cutoff_reached = true;
            to_elide.insert((message_index, block_index));
        }
    }
    to_elide
}

// PERF-DIVERGENCE(senpi coding-agent messages.ts): elideOldImages returns the input array when nothing is elided and maps the rest; we take the history by value, return that same vector when nothing is elided and move every message that keeps its content instead of deep-copying it.
pub fn elide_old_images(messages: Vec<Value>, options: &ElideOldImagesOptions) -> Vec<Value> {
    let to_elide = select_elided_images(
        &messages,
        value_is_assistant,
        value_image_content,
        value_image_len,
        options,
    );
    if to_elide.is_empty() {
        return messages;
    }

    messages
        .into_iter()
        .enumerate()
        .map(|(message_index, message)| {
            let role = message.get("role").and_then(Value::as_str);
            if role != Some("user") && role != Some("toolResult") {
                return message;
            }
            let Some(Value::Array(content)) = message.get("content") else {
                return message;
            };
            if !content
                .iter()
                .enumerate()
                .any(|(block_index, _)| to_elide.contains(&(message_index, block_index)))
            {
                return message;
            }
            let replaced = replace_elided_images(content, |block_index| {
                to_elide.contains(&(message_index, block_index))
            });
            let mut updated = message;
            updated["content"] = Value::Array(dedupe_consecutive_placeholder(
                &replaced,
                IMAGE_ELISION_PLACEHOLDER,
            ));
            updated
        })
        .collect()
}

pub fn convert_to_llm_for_transport(
    messages: Vec<Value>,
    options: &TransportConvertOptions,
) -> Vec<Value> {
    let converted = convert_to_llm(messages);
    if !options.block_images {
        return elide_old_images(converted, &options.elide);
    }
    converted
        .into_iter()
        .map(|message| {
            let role = message.get("role").and_then(Value::as_str);
            if role != Some("user") && role != Some("toolResult") {
                return message;
            }
            let Some(Value::Array(content)) = message.get("content") else {
                return message;
            };
            if !content.iter().any(block_is_image) {
                return message;
            }
            let replaced: Vec<Value> = content
                .iter()
                .map(|block| {
                    if block_is_image(block) {
                        text_block(BLOCKED_IMAGE_PLACEHOLDER.to_owned())
                    } else {
                        block.clone()
                    }
                })
                .collect();
            let mut updated = message;
            updated["content"] = Value::Array(dedupe_consecutive_placeholder(
                &replaced,
                BLOCKED_IMAGE_PLACEHOLDER,
            ));
            updated
        })
        .collect()
}

/// The provider transport conversion the Agent runs on every request: `convert_to_llm_for_transport`
/// over the session's typed agent messages, producing the provider messages a JSON round trip of
/// each message through that function and back would produce.
// PERF-DIVERGENCE(senpi coding-agent sdk.ts / messages.ts): convertToLlmForTransport maps the message objects directly; the port used to serialize every agent message to JSON, convert the JSON and deserialize each result on every provider request (O(transcript) on the runtime thread), and now runs the same projection, failed-turn filter and image policy on the typed messages, applying the few normalizations that round trip made.
pub fn convert_agent_messages_for_transport(
    messages: Vec<AgentMessage>,
    options: &TransportConvertOptions,
) -> Vec<Message> {
    // The JSON conversion dispatches on a custom message's `role` field, the typed one on its
    // variant; they only disagree when a hand-built message carries another kind's role.
    if messages.iter().any(has_non_canonical_custom_role) {
        return convert_agent_messages_via_json(messages, options);
    }
    // Same projection and failed-turn filter as the JSON `convert_to_llm` (the bash text, the
    // summary wrappers and the custom content are built from the same fields), with the same
    // reply-language notes (omo#11527); the messages are moved, not copied, either way.
    let projected = match crate::user_language::reply_language_edits(&messages) {
        Some(edits) => crate::user_language::convert_to_llm_with_reply_language(
            messages.into_iter().map(std::borrow::Cow::Owned),
            edits,
        ),
        None => maho_agent::harness::messages::convert_to_llm(messages),
    };
    let mut converted = match normalize_as_json_round_trips(projected) {
        Ok(converted) => converted,
        // A non-finite cost serializes as null and fails to deserialize, which sent the whole
        // JSON conversion to this projection without the image policy.
        Err(converted) => return converted,
    };
    if options.block_images {
        block_typed_images(&mut converted);
        return converted;
    }
    elide_old_typed_images(converted, &options.elide)
}

/// `convert_to_llm` over each message's JSON followed by deserializing each result, computed on the
/// typed messages: the projection and failed-turn filter of `convert_agent_messages_for_transport`
/// without its image policy. `None` where the two are not proven equal: a hand-built custom message
/// whose `role` names another kind, or a kept message with a non-finite cost (whose JSON fails to
/// deserialize).
// PERF-DIVERGENCE(senpi compaction context-pipeline.ts): upstream converts the message objects in place; the port serialized every agent message and deserialized each converted one on every context event, and now converts the typed messages where that is proven equal.
pub fn convert_agent_messages_to_llm(messages: &[AgentMessage]) -> Option<Vec<Message>> {
    if messages.iter().any(has_non_canonical_custom_role) {
        return None;
    }
    // omo#11527: the same reply-language notes the JSON `convert_to_llm` inserts, each message
    // still cloned once.
    let converted = match crate::user_language::reply_language_edits(messages) {
        Some(edits) => crate::user_language::convert_to_llm_with_reply_language(
            messages.iter().map(std::borrow::Cow::Borrowed),
            edits,
        ),
        None => maho_agent::harness::messages::convert_to_llm_ref(messages),
    };
    normalize_as_json_round_trips(converted).ok()
}

/// `serde_json::from_value(serde_json::to_value(message))` for each provider message, without the
/// round trip; `None` when a message has a non-finite cost, whose JSON fails to deserialize.
pub fn round_trip_messages_through_json(messages: Vec<Message>) -> Option<Vec<Message>> {
    normalize_as_json_round_trips(messages).ok()
}

/// Returns `true` when `messages` consists solely of provider `User`, non-failed `Assistant`, and
/// `ToolResult` messages that `convert_to_llm` plus a JSON round trip would return unchanged
/// (no dropped failed turns, no custom/unknown messages, no reply-language edits, no non-finite
/// costs, and no JSON-lossy null/non-finite fields).
pub fn is_unchanged_llm_transcript(messages: &[AgentMessage]) -> bool {
    let all_plain_llm = messages.iter().all(|message| match message {
        AgentMessage::Llm(Message::User(user)) => !matches!(user.details, Some(Value::Null)),
        AgentMessage::Llm(Message::Assistant(assistant)) => {
            !matches!(
                assistant.stop_reason,
                maho_ai::types::StopReason::Error | maho_ai::types::StopReason::Aborted
            ) && usage_cost_is_finite(&assistant.usage)
                && !assistant_has_json_lossy_fields(assistant)
        }
        AgentMessage::Llm(Message::ToolResult(result)) => {
            !matches!(result.details, Some(Value::Null))
                && result.usage.as_ref().is_none_or(usage_cost_is_finite)
        }
        _ => false,
    });
    all_plain_llm && crate::user_language::reply_language_edits(messages).is_none()
}

/// `Ok` with what a JSON round trip reads back for each message, or `Err` with the messages
/// untouched when one has a non-finite cost (the round trip fails to deserialize it).
fn normalize_as_json_round_trips(mut messages: Vec<Message>) -> Result<Vec<Message>, Vec<Message>> {
    if messages.iter().any(has_non_finite_usage_cost) {
        return Err(messages);
    }
    messages.iter_mut().for_each(normalize_as_json_round_trip);
    Ok(messages)
}

/// The JSON round trip the transport conversion ran before it was typed; kept for the hand-built
/// custom messages whose role field disagrees with their kind.
fn convert_agent_messages_via_json(
    messages: Vec<AgentMessage>,
    options: &TransportConvertOptions,
) -> Vec<Message> {
    let values = messages
        .iter()
        .map(crate::agent_session::session_message_to_value)
        .collect::<Result<Vec<_>, _>>();
    let converted = values.and_then(|values| {
        convert_to_llm_for_transport(values, options)
            .into_iter()
            .map(serde_json::from_value::<Message>)
            .collect::<Result<Vec<_>, _>>()
    });
    converted.unwrap_or_else(|_| maho_agent::harness::messages::convert_to_llm(messages))
}

fn has_non_canonical_custom_role(message: &AgentMessage) -> bool {
    let AgentMessage::Custom(custom) = message else {
        return false;
    };
    let role = match custom {
        CustomAgentMessage::BashExecution(message) => &message.role,
        CustomAgentMessage::Custom(message) => &message.role,
        CustomAgentMessage::BranchSummary(message) => &message.role,
        CustomAgentMessage::CompactionSummary(message) => &message.role,
    };
    role.as_str() != maho_agent::harness::messages::custom_agent_message_role(custom)
}

fn usage_cost_is_finite(usage: &Usage) -> bool {
    let cost = usage.cost;
    [
        cost.input,
        cost.output,
        cost.cache_read,
        cost.cache_write,
        cost.total,
    ]
    .iter()
    .all(|value| value.is_finite())
}

fn has_non_finite_usage_cost(message: &Message) -> bool {
    match message {
        Message::Assistant(assistant) => !usage_cost_is_finite(&assistant.usage),
        Message::ToolResult(result) => result
            .usage
            .as_ref()
            .is_some_and(|usage| !usage_cost_is_finite(usage)),
        Message::System(_) | Message::User(_) | Message::ConfigurationUpdate(_) => false,
    }
}

fn is_non_finite(value: Option<f64>) -> bool {
    value.is_some_and(|value| !value.is_finite())
}

fn is_non_finite_diagnostic_code(
    code: Option<&maho_ai::utils::diagnostics::DiagnosticCode>,
) -> bool {
    matches!(
        code,
        Some(maho_ai::utils::diagnostics::DiagnosticCode::Number(number)) if !number.is_finite()
    )
}

fn assistant_has_json_lossy_fields(assistant: &AssistantMessage) -> bool {
    matches!(
        assistant
            .deferred
            .as_ref()
            .and_then(|deferred| deferred.data.as_ref()),
        Some(Value::Null)
    ) || assistant
        .prompt_cache_diagnostics
        .as_ref()
        .is_some_and(|diagnostics| {
            is_non_finite(diagnostics.cache_missed_tokens)
                || is_non_finite(diagnostics.comparison_reusable_tokens)
        })
        || assistant.diagnostics.iter().flatten().any(|diagnostic| {
            diagnostic
                .error
                .as_ref()
                .is_some_and(|error| is_non_finite_diagnostic_code(error.code.as_ref()))
        })
}

/// What a JSON round trip changes on a provider message: an optional JSON value holding null and an
/// optional non-finite number (serialized as null) both read back as absent.
fn normalize_as_json_round_trip(message: &mut Message) {
    match message {
        Message::ToolResult(result) => {
            if matches!(result.details, Some(Value::Null)) {
                result.details = None;
            }
        }
        Message::System(system) => {
            for tool in &mut system.tools_added {
                if matches!(tool.output_schema, Some(Value::Null)) {
                    tool.output_schema = None;
                }
            }
        }
        Message::Assistant(assistant) => {
            if !assistant_has_json_lossy_fields(assistant) {
                return;
            }
            let assistant = std::sync::Arc::make_mut(assistant);
            if let Some(deferred) = assistant.deferred.as_mut()
                && matches!(deferred.data, Some(Value::Null))
            {
                deferred.data = None;
            }
            if let Some(diagnostics) = assistant.prompt_cache_diagnostics.as_mut() {
                diagnostics.cache_missed_tokens = diagnostics
                    .cache_missed_tokens
                    .filter(|value| value.is_finite());
                diagnostics.comparison_reusable_tokens = diagnostics
                    .comparison_reusable_tokens
                    .filter(|value| value.is_finite());
            }
            for diagnostic in assistant.diagnostics.iter_mut().flatten() {
                if let Some(error) = diagnostic.error.as_mut()
                    && is_non_finite_diagnostic_code(error.code.as_ref())
                {
                    error.code = None;
                }
            }
        }
        Message::User(_) | Message::ConfigurationUpdate(_) => {}
    }
}

fn typed_is_assistant(message: &Message) -> bool {
    matches!(message, Message::Assistant(_))
}

/// Content array of a user or tool-result message (a plain-text user message has none).
fn typed_image_content(message: &Message) -> Option<&[ContentBlock]> {
    match message {
        Message::User(UserMessage {
            content: UserContent::Blocks(content),
            ..
        }) => Some(content.as_slice()),
        Message::ToolResult(result) => Some(result.content.as_slice()),
        _ => None,
    }
}

fn typed_image_content_mut(message: &mut Message) -> Option<&mut Vec<ContentBlock>> {
    match message {
        Message::User(UserMessage {
            content: UserContent::Blocks(content),
            ..
        }) => Some(content),
        Message::ToolResult(result) => Some(&mut result.content),
        _ => None,
    }
}

fn typed_image_len(block: &ContentBlock) -> Option<usize> {
    match block {
        ContentBlock::Image(image) => Some(image.data.len()),
        _ => None,
    }
}

/// Typed `dedupe_consecutive_placeholder`.
fn dedupe_consecutive_typed_placeholder(
    content: Vec<ContentBlock>,
    placeholder: &str,
) -> Vec<ContentBlock> {
    let is_placeholder = |block: &ContentBlock| matches!(block, ContentBlock::Text(text) if text.text.starts_with(placeholder));
    let mut out: Vec<ContentBlock> = Vec::with_capacity(content.len());
    for block in content {
        let is_duplicate = is_placeholder(&block) && out.last().is_some_and(is_placeholder);
        if !is_duplicate {
            out.push(block);
        }
    }
    out
}

/// Typed `replace_elided_images`.
fn replace_elided_typed_images(
    content: Vec<ContentBlock>,
    is_elided: impl Fn(usize) -> bool,
) -> Vec<ContentBlock> {
    let mut replaced = Vec::with_capacity(content.len());
    let mut pending = Vec::new();
    for (index, block) in content.into_iter().enumerate() {
        if let ContentBlock::Image(image) = &block
            && is_elided(index)
        {
            pending.push(image_content_id(&image.data));
            continue;
        }
        if !pending.is_empty() {
            replaced.push(ContentBlock::text(elision_placeholder_text(&pending)));
            pending.clear();
        }
        replaced.push(block);
    }
    if !pending.is_empty() {
        replaced.push(ContentBlock::text(elision_placeholder_text(&pending)));
    }
    replaced
}

/// Typed `elide_old_images`.
fn elide_old_typed_images(
    mut messages: Vec<Message>,
    options: &ElideOldImagesOptions,
) -> Vec<Message> {
    let to_elide = select_elided_images(
        &messages,
        typed_is_assistant,
        typed_image_content,
        typed_image_len,
        options,
    );
    if to_elide.is_empty() {
        return messages;
    }
    for (message_index, message) in messages.iter_mut().enumerate() {
        let Some(content) = typed_image_content_mut(message) else {
            continue;
        };
        if !(0..content.len()).any(|block_index| to_elide.contains(&(message_index, block_index))) {
            continue;
        }
        let replaced = replace_elided_typed_images(std::mem::take(content), |block_index| {
            to_elide.contains(&(message_index, block_index))
        });
        *content = dedupe_consecutive_typed_placeholder(replaced, IMAGE_ELISION_PLACEHOLDER);
    }
    messages
}

/// Typed image blocking of `convert_to_llm_for_transport` (the `images.blockImages` setting).
fn block_typed_images(messages: &mut [Message]) {
    for message in messages {
        let Some(content) = typed_image_content_mut(message) else {
            continue;
        };
        if !content
            .iter()
            .any(|block| matches!(block, ContentBlock::Image(_)))
        {
            continue;
        }
        let replaced = std::mem::take(content)
            .into_iter()
            .map(|block| match block {
                ContentBlock::Image(_) => ContentBlock::text(BLOCKED_IMAGE_PLACEHOLDER),
                other => other,
            })
            .collect();
        *content = dedupe_consecutive_typed_placeholder(replaced, BLOCKED_IMAGE_PLACEHOLDER);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BT: &str = "\u{60}";

    #[test]
    fn bash_execution_text_matches_the_ts_shape() {
        let message = json!({
            "role": "bashExecution",
            "command": "ls",
            "output": "a\nb",
            "exitCode": 0,
            "cancelled": false,
            "truncated": false,
            "timestamp": 1,
        });
        assert_eq!(
            bash_execution_to_text(&message),
            format!("Ran {BT}ls{BT}\n{BT}{BT}{BT}\na\nb\n{BT}{BT}{BT}")
        );
    }

    #[test]
    fn bash_execution_text_reports_no_output_cancellation_exit_and_truncation() {
        let message = json!({
            "role": "bashExecution",
            "command": "x",
            "output": "",
            "exitCode": 2,
            "cancelled": false,
            "truncated": true,
            "fullOutputPath": "/tmp/full.txt",
            "timestamp": 1,
        });
        assert_eq!(
            bash_execution_to_text(&message),
            format!(
                "Ran {BT}x{BT}\n(no output)\n\nCommand exited with code 2\n\n[Output truncated. Full output: /tmp/full.txt]"
            )
        );
        let cancelled = json!({ "command": "y", "output": "", "cancelled": true, "truncated": false, "timestamp": 1 });
        assert_eq!(
            bash_execution_to_text(&cancelled),
            format!("Ran {BT}y{BT}\n(no output)\n\n(command cancelled)")
        );
    }

    #[test]
    fn convert_to_llm_projects_custom_roles_and_keeps_passthrough_messages() {
        let messages = vec![
            json!({ "role": "user", "content": "hi", "timestamp": 1 }),
            json!({ "role": "bashExecution", "command": "ls", "output": "o", "timestamp": 2, "extra": "kept" }),
            json!({ "role": "custom", "customType": "goal-continuation", "content": "c", "display": false, "timestamp": 3 }),
            json!({ "role": "branchSummary", "summary": "s", "fromId": "a", "timestamp": 4 }),
            json!({ "role": "compactionSummary", "summary": "c", "tokensBefore": 5, "timestamp": 6 }),
        ];
        let converted = convert_to_llm(messages);
        assert_eq!(converted.len(), 5);
        assert_eq!(converted[0]["role"], "user");
        assert_eq!(converted[1]["role"], "user");
        assert_eq!(
            converted[1]["content"][0]["text"],
            format!("Ran {BT}ls{BT}\n{BT}{BT}{BT}\no\n{BT}{BT}{BT}")
        );
        assert_eq!(converted[2]["content"][0]["text"], "c");
        assert_eq!(
            converted[3]["content"][0]["text"],
            format!("{BRANCH_SUMMARY_PREFIX}s{BRANCH_SUMMARY_SUFFIX}")
        );
        assert_eq!(
            converted[4]["content"][0]["text"],
            format!("{COMPACTION_SUMMARY_PREFIX}c{COMPACTION_SUMMARY_SUFFIX}")
        );
    }

    #[test]
    fn convert_to_llm_copies_context_provenance_onto_projected_messages() {
        let provenance = json!({ "origin": "extension" });
        let messages = vec![
            json!({ "role": "bashExecution", "command": "ls", "output": "", "timestamp": 1, "__piContextProvenance": provenance }),
            json!({ "role": "custom", "customType": "t", "content": "c", "display": false, "timestamp": 2, "__piContextProvenance": provenance }),
            json!({ "role": "branchSummary", "summary": "s", "fromId": "a", "timestamp": 3, "__piContextProvenance": provenance }),
            json!({ "role": "compactionSummary", "summary": "c", "tokensBefore": 5, "timestamp": 4, "__piContextProvenance": provenance }),
            json!({ "role": "custom", "customType": "t", "content": "plain", "display": false, "timestamp": 5 }),
        ];
        let converted = convert_to_llm(messages);
        for message in &converted[..4] {
            assert_eq!(
                message[maho_ai::context_provenance::CONTEXT_PROVENANCE_FIELD],
                provenance
            );
        }
        assert!(
            converted[4]
                .get(maho_ai::context_provenance::CONTEXT_PROVENANCE_FIELD)
                .is_none()
        );
    }

    #[test]
    fn convert_to_llm_drops_excluded_bash_messages() {
        let messages = vec![
            json!({ "role": "bashExecution", "command": "x", "output": "", "excludeFromContext": true, "timestamp": 1 }),
        ];
        assert!(convert_to_llm(messages).is_empty());
        assert!(!is_context_excluded_custom_message(
            GOAL_CONTINUATION_MESSAGE_TYPE
        ));
        let kept = vec![json!({ "role": "user", "content": "x", "timestamp": 1 })];
        assert_eq!(filter_context_excluded_messages(kept.clone()), kept);
    }

    #[test]
    fn elided_images_are_grouped_with_content_identity() {
        let content = vec![
            json!({"type":"image","data":"first"}),
            json!({"type":"image","data":"second"}),
            json!({"type":"text","text":"keep"}),
            json!({"type":"image","data":"third"}),
        ];
        let replaced = replace_elided_images(&content, |index| index != 2);
        assert_eq!(replaced.len(), 3);
        assert_eq!(
            replaced[0]["text"],
            format!(
                "{IMAGE_ELISION_PLACEHOLDER} (image ids: {})",
                [image_content_id("first"), image_content_id("second")].join(", ")
            )
        );
        assert_eq!(replaced[1]["text"], "keep");
        assert_eq!(
            replaced[2]["text"],
            format!(
                "{IMAGE_ELISION_PLACEHOLDER} (image id: {})",
                image_content_id("third")
            )
        );
    }

    #[test]
    fn convert_to_llm_drops_failed_assistant_turns_and_their_tool_results() {
        let messages = vec![
            json!({ "role": "assistant", "content": [{ "type": "toolCall", "id": "t1" }], "stopReason": "toolUse", "timestamp": 1 }),
            json!({ "role": "toolResult", "toolCallId": "t1", "toolName": "x", "content": [], "isError": false, "timestamp": 2 }),
            json!({ "role": "assistant", "content": [{ "type": "toolCall", "id": "t2" }], "stopReason": "error", "timestamp": 3 }),
            json!({ "role": "toolResult", "toolCallId": "t2", "toolName": "x", "content": [], "isError": false, "timestamp": 4 }),
        ];
        let converted = convert_to_llm(messages);
        assert_eq!(converted.len(), 2);
        assert_eq!(converted[0]["stopReason"], "toolUse");
        assert_eq!(converted[1]["toolCallId"], "t1");
    }

    #[test]
    fn a_tool_call_claimed_by_a_kept_turn_is_not_dropped() {
        let messages = vec![
            json!({ "role": "assistant", "content": [{ "type": "toolCall", "id": "t1" }], "stopReason": "error", "timestamp": 1 }),
            json!({ "role": "assistant", "content": [{ "type": "toolCall", "id": "t1" }], "stopReason": "toolUse", "timestamp": 2 }),
            json!({ "role": "toolResult", "toolCallId": "t1", "content": [], "timestamp": 3 }),
        ];
        let converted = convert_to_llm(messages);
        assert_eq!(converted.len(), 2);
        assert_eq!(converted[1]["role"], "toolResult");
    }

    #[test]
    fn create_helpers_emit_iso_timestamps_as_epoch_millis() {
        let message = create_branch_summary_message("s", "id", "2026-09-24T01:49:15.521Z");
        assert_eq!(message["timestamp"], 1790214555521i64);
        assert_eq!(message["role"], "branchSummary");
        assert_eq!(message["fromId"], "id");
        let message = create_compaction_summary_message(
            "s",
            10,
            "2026-09-24T01:49:15.521Z",
            Some(json!({ "k": 1 })),
        );
        assert_eq!(message["details"]["k"], 1);
        assert_eq!(message["tokensBefore"], 10);
        let message = create_custom_message(
            "t",
            Value::from("body"),
            true,
            None,
            "2026-09-24T01:49:15.521Z",
        );
        assert_eq!(message["display"], true);
        assert!(message.get("details").is_none());
    }

    #[test]
    fn dedupe_consecutive_placeholder_removes_adjacent_repeats_only() {
        let content = vec![
            text_block(IMAGE_ELISION_PLACEHOLDER.to_owned()),
            text_block(IMAGE_ELISION_PLACEHOLDER.to_owned()),
            text_block("other".to_owned()),
            text_block(IMAGE_ELISION_PLACEHOLDER.to_owned()),
        ];
        let deduped = dedupe_consecutive_placeholder(&content, IMAGE_ELISION_PLACEHOLDER);
        assert_eq!(deduped.len(), 3);
        assert_eq!(deduped[1]["text"], "other");
    }

    #[test]
    fn dedupe_consecutive_placeholder_handles_elided_image_suffixes() {
        let p1 = elision_placeholder(&["id1".into()]);
        let p2 = elision_placeholder(&["id2".into()]);
        let content = vec![p1, p2];
        let deduped = dedupe_consecutive_placeholder(&content, IMAGE_ELISION_PLACEHOLDER);
        assert_eq!(deduped.len(), 1);
    }

    fn image_message(data_len: usize, timestamp: i64) -> Value {
        json!({
            "role": "user",
            "content": [{ "type": "image", "data": "x".repeat(data_len), "mimeType": "image/png" }],
            "timestamp": timestamp,
        })
    }

    #[test]
    fn elide_old_images_keeps_the_newest_and_replaces_the_rest_over_budget() {
        let messages = vec![
            image_message(10, 1),
            image_message(10, 2),
            image_message(10, 3),
        ];
        let options = ElideOldImagesOptions {
            budget_bytes: Some(20),
            always_keep_newest: Some(1),
            ..Default::default()
        };
        let elided = elide_old_images(messages, &options);
        assert_eq!(elided[2]["content"][0]["type"], "image");
        assert_eq!(elided[1]["content"][0]["type"], "image");
        assert_eq!(elided[0]["content"][0]["type"], "text");
        assert_eq!(
            elided[0]["content"][0]["text"],
            format!(
                "{IMAGE_ELISION_PLACEHOLDER} (image id: {})",
                image_content_id(&"x".repeat(10))
            )
        );
    }

    #[test]
    fn elide_old_images_returns_the_input_when_everything_fits() {
        let messages = vec![image_message(1, 1)];
        let elided = elide_old_images(messages.clone(), &ElideOldImagesOptions::default());
        assert_eq!(elided, messages);
    }

    #[test]
    fn block_images_replaces_every_image() {
        let messages = vec![image_message(1, 1)];
        let options = TransportConvertOptions {
            block_images: true,
            ..Default::default()
        };
        let converted = convert_to_llm_for_transport(messages, &options);
        assert_eq!(converted[0]["content"][0]["type"], "text");
        assert_eq!(
            converted[0]["content"][0]["text"],
            BLOCKED_IMAGE_PLACEHOLDER
        );
    }
    #[test]
    fn transport_conversion_keeps_untouched_messages_byte_identical() {
        let user = json!({ "role": "user", "content": [{ "type": "text", "text": "hi" }, { "type": "image", "data": "aa", "mimeType": "image/png" }], "timestamp": 1 });
        let assistant = json!({ "role": "assistant", "content": [{ "type": "toolCall", "id": "t1", "name": "read", "arguments": { "path": "a" } }], "stopReason": "toolUse", "timestamp": 2 });
        let tool_result = json!({ "role": "toolResult", "toolCallId": "t1", "toolName": "read", "content": [{ "type": "text", "text": "body" }], "isError": false, "timestamp": 3 });
        let custom = json!({ "role": "custom", "customType": "t", "content": [{ "type": "text", "text": "wake" }], "display": false, "timestamp": 4, "__piContextProvenance": { "origin": "extension" } });
        let messages = vec![user.clone(), assistant.clone(), tool_result.clone(), custom];
        let options = TransportConvertOptions {
            elide: ElideOldImagesOptions {
                budget_bytes: Some(TRANSPORT_IMAGE_BUDGET_BYTES),
                always_keep_newest: Some(1),
                max_historical_images: None,
            },
            block_images: false,
        };
        let converted = convert_to_llm_for_transport(messages, &options);
        let expected = vec![
            user,
            assistant,
            tool_result,
            json!({ "role": "user", "content": [{ "type": "text", "text": "wake" }], "timestamp": 4, "__piContextProvenance": { "origin": "extension" } }),
        ];
        assert_eq!(
            serde_json::to_string(&converted).expect("serialize"),
            serde_json::to_string(&expected).expect("serialize")
        );
    }

    fn agent_message(value: Value) -> AgentMessage {
        serde_json::from_value(value).expect("agent message")
    }

    fn typed_image(fill: &str) -> Value {
        json!({ "type": "image", "data": fill.repeat(8), "mimeType": "image/png" })
    }

    fn assistant_value(stop: &str, content: Value, timestamp: i64) -> Value {
        json!({ "role": "assistant", "content": content, "api": "a", "provider": "p", "model": "m",
            "usage": { "input": 1, "output": 2, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 3,
                "cost": { "input": 0.5, "output": 0.25, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.75 } },
            "stopReason": stop, "timestamp": timestamp })
    }

    fn assistant_mut(message: &mut AgentMessage) -> &mut AssistantMessage {
        let AgentMessage::Llm(Message::Assistant(assistant)) = message else {
            panic!("assistant message");
        };
        std::sync::Arc::make_mut(assistant)
    }

    /// Every message kind, images in user, custom and tool-result content (adjacent ones, and one
    /// next to an existing placeholder), a failed turn with its tool result, an excluded bash run,
    /// and the optional fields a JSON round trip reads back as absent.
    fn transport_transcript() -> Vec<AgentMessage> {
        let mut system = agent_message(json!({ "role": "system", "content": "sys",
            "toolsAdded": [{ "name": "t", "description": "d", "parameters": { "type": "object" } }], "timestamp": 0 }));
        if let AgentMessage::Llm(Message::System(system)) = &mut system {
            system.tools_added[0].output_schema = Some(Value::Null);
        }
        let mut tool_use = agent_message(assistant_value(
            "toolUse",
            json!([{ "type": "thinking", "thinking": "plan" }, { "type": "toolCall", "id": "call_1", "name": "read", "arguments": { "path": "a", "n": 1 } }]),
            5,
        ));
        let assistant = assistant_mut(&mut tool_use);
        assistant.deferred = serde_json::from_value(
            json!({ "provider": "p", "modelId": "m", "api": "a", "id": "d" }),
        )
        .expect("deferred");
        assistant.deferred.as_mut().expect("deferred").data = Some(Value::Null);
        assistant.prompt_cache_diagnostics = serde_json::from_value(
            json!({ "type": "miss", "cacheMissedTokens": 1.0, "comparisonReusableTokens": 2.0 }),
        )
        .expect("prompt cache diagnostics");
        assistant
            .prompt_cache_diagnostics
            .as_mut()
            .expect("prompt cache diagnostics")
            .cache_missed_tokens = Some(f64::INFINITY);
        assistant.diagnostics = serde_json::from_value(
            json!([{ "type": "retry", "timestamp": 5, "error": { "message": "m", "code": 1.5 } }]),
        )
        .expect("diagnostics");
        assistant.diagnostics.as_mut().expect("diagnostics")[0]
            .error
            .as_mut()
            .expect("error")
            .code = Some(maho_ai::utils::diagnostics::DiagnosticCode::Number(
            f64::NAN,
        ));
        let mut tool_result = agent_message(
            json!({ "role": "toolResult", "toolCallId": "call_1", "toolName": "read",
            "content": [typed_image("d"), { "type": "text", "text": format!("{IMAGE_ELISION_PLACEHOLDER} (image id: old)") }, typed_image("e")],
            "isError": false, "timestamp": 6 }),
        );
        if let AgentMessage::Llm(Message::ToolResult(result)) = &mut tool_result {
            result.details = Some(Value::Null);
        }
        vec![
            system,
            agent_message(json!({ "role": "user", "content": "hi", "timestamp": 1 })),
            agent_message(
                json!({ "role": "user", "content": [{ "type": "text", "text": "look" }, typed_image("a"), typed_image("b")], "timestamp": 2 }),
            ),
            agent_message(
                json!({ "role": "custom", "customType": GOAL_CONTINUATION_MESSAGE_TYPE, "content": "wake", "display": false, "details": { "k": 1 }, "timestamp": 3 }),
            ),
            agent_message(
                json!({ "role": "custom", "customType": "t", "content": [{ "type": "text", "text": "shot" }, typed_image("c")], "display": true, "timestamp": 4 }),
            ),
            tool_use,
            tool_result,
            agent_message(
                json!({ "role": "bashExecution", "command": "make", "output": "err", "exitCode": 1, "cancelled": false, "truncated": true, "fullOutputPath": "/tmp/out", "timestamp": 7 }),
            ),
            agent_message(
                json!({ "role": "bashExecution", "command": "x", "output": "", "cancelled": false, "truncated": false, "excludeFromContext": true, "timestamp": 8 }),
            ),
            agent_message(assistant_value(
                "error",
                json!([{ "type": "toolCall", "id": "call_2", "name": "read", "arguments": {} }]),
                9,
            )),
            agent_message(
                json!({ "role": "toolResult", "toolCallId": "call_2", "toolName": "read", "content": [typed_image("g")], "isError": true, "timestamp": 10 }),
            ),
            agent_message(
                json!({ "role": "branchSummary", "summary": "branch", "fromId": "x", "timestamp": 11 }),
            ),
            agent_message(
                json!({ "role": "compactionSummary", "summary": "compact", "tokensBefore": 9, "details": { "files": [] }, "timestamp": 12 }),
            ),
            agent_message(
                json!({ "role": "configurationUpdate", "content": [{ "type": "text", "text": "effort" }], "effort": "high", "timestamp": 13 }),
            ),
            agent_message(assistant_value(
                "stop",
                json!([{ "type": "text", "text": "done" }]),
                14,
            )),
            agent_message(
                json!({ "role": "user", "content": [typed_image("f"), { "type": "text", "text": "now" }], "timestamp": 15 }),
            ),
        ]
    }

    fn has_text_starting_with(messages: &[Message], prefix: &str) -> bool {
        messages
            .iter()
            .filter_map(typed_image_content)
            .flatten()
            .any(|block| matches!(block, ContentBlock::Text(text) if text.text.starts_with(prefix)))
    }

    fn has_image(messages: &[Message]) -> bool {
        messages
            .iter()
            .filter_map(typed_image_content)
            .flatten()
            .any(|block| matches!(block, ContentBlock::Image(_)))
    }

    fn elide_options(
        budget_bytes: usize,
        max_historical_images: Option<usize>,
    ) -> TransportConvertOptions {
        TransportConvertOptions {
            elide: ElideOldImagesOptions {
                budget_bytes: Some(budget_bytes),
                always_keep_newest: Some(1),
                max_historical_images,
            },
            block_images: false,
        }
    }

    #[test]
    fn typed_transport_conversion_matches_the_json_round_trip() {
        let transcript = transport_transcript();
        let blocked = TransportConvertOptions {
            block_images: true,
            ..elide_options(TRANSPORT_IMAGE_BUDGET_BYTES, None)
        };
        for options in [
            elide_options(20, None),
            elide_options(TRANSPORT_IMAGE_BUDGET_BYTES, Some(1)),
            elide_options(TRANSPORT_IMAGE_BUDGET_BYTES, None),
            blocked,
        ] {
            let typed = convert_agent_messages_for_transport(transcript.clone(), &options);
            let via_json = convert_agent_messages_via_json(transcript.clone(), &options);
            assert_eq!(typed, via_json, "options: {options:?}");
            // The failed turn and its tool result are dropped, the excluded bash run skipped.
            assert_eq!(typed.len(), transcript.len() - 3);
            if options.block_images {
                assert!(!has_image(&typed));
                assert!(has_text_starting_with(&typed, BLOCKED_IMAGE_PLACEHOLDER));
            } else if options.elide.budget_bytes == Some(20)
                || options.elide.max_historical_images.is_some()
            {
                assert!(has_image(&typed));
                assert!(has_text_starting_with(&typed, &grouped_elision_prefix()));
            } else {
                assert!(!has_text_starting_with(&typed, &grouped_elision_prefix()));
            }
        }
    }

    /// The placeholder of the two adjacent images in the third message, written only when the
    /// policy elides them (the tool result already holds a single-id placeholder).
    fn grouped_elision_prefix() -> String {
        format!("{IMAGE_ELISION_PLACEHOLDER} (image ids")
    }

    #[test]
    fn typed_transport_conversion_matches_the_json_round_trip_on_a_non_finite_cost() {
        let options = elide_options(20, None);
        // A kept turn whose cost cannot cross JSON: the image policy is skipped for the whole request.
        let mut transcript = transport_transcript();
        assistant_mut(&mut transcript[5]).usage.cost.total = f64::NAN;
        let typed = convert_agent_messages_for_transport(transcript.clone(), &options);
        let via_json = convert_agent_messages_via_json(transcript, &options);
        assert_eq!(format!("{typed:?}"), format!("{via_json:?}"));
        assert!(!has_text_starting_with(&typed, &grouped_elision_prefix()));
        // On a dropped failed turn it never reaches the deserializer, so the policy still applies.
        let mut transcript = transport_transcript();
        assistant_mut(&mut transcript[9]).usage.cost.total = f64::NAN;
        let typed = convert_agent_messages_for_transport(transcript.clone(), &options);
        let via_json = convert_agent_messages_via_json(transcript, &options);
        assert_eq!(typed, via_json);
        assert!(has_text_starting_with(&typed, &grouped_elision_prefix()));
    }

    #[test]
    fn typed_transport_conversion_follows_the_role_field_of_a_hand_built_custom_message() {
        let options = elide_options(TRANSPORT_IMAGE_BUDGET_BYTES, None);
        let transcript = vec![AgentMessage::Custom(CustomAgentMessage::Custom(
            maho_agent::harness::messages::CustomMessage {
                role: "user".to_owned(),
                custom_type: "t".to_owned(),
                content: maho_agent::harness::messages::CustomMessageContent::Text("x".to_owned()),
                display: false,
                details: None,
                timestamp: 1,
            },
        ))];
        let typed = convert_agent_messages_for_transport(transcript.clone(), &options);
        assert_eq!(typed, convert_agent_messages_via_json(transcript, &options));
        assert!(matches!(
            &typed[..],
            [Message::User(UserMessage { content: UserContent::Text(text), .. })] if text == "x"
        ));
    }

    #[test]
    fn typed_transport_conversion_inserts_the_json_reply_language_note() {
        let options = elide_options(TRANSPORT_IMAGE_BUDGET_BYTES, None);
        let transcript = vec![
            agent_message(
                json!({ "role": "user", "content": "이 파일 좀 읽어줘", "timestamp": 1 }),
            ),
            agent_message(assistant_value(
                "toolUse",
                json!([{ "type": "toolCall", "id": "call_1", "name": "read", "arguments": { "path": "a" } }]),
                2,
            )),
            agent_message(
                json!({ "role": "toolResult", "toolCallId": "call_1", "toolName": "read",
                "content": [{ "type": "text", "text": "x ".repeat(2_500) }], "isError": false, "timestamp": 3 }),
            ),
            agent_message(assistant_value(
                "stop",
                json!([{ "type": "text", "text": "done" }]),
                4,
            )),
        ];
        let typed = convert_agent_messages_for_transport(transcript.clone(), &options);
        assert_eq!(
            typed,
            convert_agent_messages_via_json(transcript.clone(), &options)
        );
        assert_eq!(typed.len(), transcript.len() + 1);
        assert!(has_text_starting_with(
            &typed,
            "Reply language: Korean (the language of the user's messages)."
        ));
        assert!(has_text_starting_with(
            &convert_agent_messages_to_llm(&transcript).expect("typed conversion"),
            "Reply language: Korean"
        ));
    }

    #[test]
    fn typed_transport_conversion_keeps_the_compaction_summary_reply_language() {
        let options = elide_options(TRANSPORT_IMAGE_BUDGET_BYTES, None);
        // The live path: the session's summary JSON read into the typed agent message.
        let summary = crate::agent_session::session_message_from_value(json!({
            "role": "compactionSummary", "summary": "digest", "tokensBefore": 10,
            "timestamp": 1, "userLanguage": "Korean"
        }))
        .expect("typed summary");
        let transcript = vec![
            summary,
            agent_message(assistant_value(
                "stop",
                json!([{ "type": "text", "text": "ok" }]),
                2,
            )),
        ];
        let expected = format!(
            "{COMPACTION_SUMMARY_PREFIX}digest{COMPACTION_SUMMARY_SUFFIX}\n\nReply language: Korean (the language of the user's messages)."
        );
        let typed = convert_agent_messages_for_transport(transcript.clone(), &options);
        assert_eq!(
            typed,
            convert_agent_messages_via_json(transcript.clone(), &options)
        );
        assert!(has_text_starting_with(&typed, &expected));
        assert!(has_text_starting_with(
            &convert_agent_messages_to_llm(&transcript).expect("typed conversion"),
            &expected
        ));
    }

    /// The conversion the compaction context hook ran: each agent message to JSON, `convert_to_llm`,
    /// each result deserialized.
    fn convert_to_llm_via_json(
        transcript: &[AgentMessage],
    ) -> Result<Vec<Message>, serde_json::Error> {
        let values = transcript
            .iter()
            .map(serde_json::to_value)
            .collect::<Result<Vec<_>, _>>()?;
        convert_to_llm(values)
            .into_iter()
            .map(serde_json::from_value)
            .collect()
    }

    fn round_trip_each(messages: &[Message]) -> Result<Vec<Message>, serde_json::Error> {
        messages
            .iter()
            .map(|message| serde_json::from_value(serde_json::to_value(message)?))
            .collect()
    }

    #[test]
    fn typed_llm_conversion_matches_the_json_conversion() {
        let transcript = transport_transcript();
        let typed = convert_agent_messages_to_llm(&transcript).expect("proven equal");
        assert_eq!(typed, convert_to_llm_via_json(&transcript).expect("json"));
        assert_eq!(typed.len(), transcript.len() - 3);
        let projected = maho_agent::harness::messages::convert_to_llm_ref(&transcript);
        assert_eq!(
            round_trip_messages_through_json(projected.clone()),
            Some(round_trip_each(&projected).expect("round trip"))
        );
        // A non-finite cost on a dropped failed turn never reaches the deserializer.
        let mut transcript = transport_transcript();
        assistant_mut(&mut transcript[9]).usage.cost.total = f64::NAN;
        assert_eq!(
            convert_agent_messages_to_llm(&transcript),
            Some(convert_to_llm_via_json(&transcript).expect("json"))
        );
    }

    #[test]
    fn typed_llm_conversion_declines_what_the_json_conversion_does_differently() {
        // A kept turn whose cost cannot cross JSON fails the JSON conversion.
        let mut transcript = transport_transcript();
        assistant_mut(&mut transcript[5]).usage.cost.total = f64::NAN;
        assert_eq!(convert_agent_messages_to_llm(&transcript), None);
        assert!(convert_to_llm_via_json(&transcript).is_err());
        let projected = maho_agent::harness::messages::convert_to_llm_ref(&transcript);
        assert_eq!(round_trip_messages_through_json(projected.clone()), None);
        assert!(round_trip_each(&projected).is_err());
        // A hand-built custom message whose role names another kind.
        let transcript = vec![AgentMessage::Custom(CustomAgentMessage::Custom(
            maho_agent::harness::messages::CustomMessage {
                role: "user".to_owned(),
                custom_type: "t".to_owned(),
                content: maho_agent::harness::messages::CustomMessageContent::Text("x".to_owned()),
                display: false,
                details: None,
                timestamp: 1,
            },
        ))];
        assert_eq!(convert_agent_messages_to_llm(&transcript), None);
    }
}
