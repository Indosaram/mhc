//! Port of `core/repeated-text.ts`: a text several messages of one request carry is sent once.
use std::collections::{HashMap, HashSet};

use maho_ai::types::{ContentBlock, Message, UserContent};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A stretch of one of a message's text blocks that another message may carry as well. A tool result or custom message
/// lists its stretches, all of one block, in ascending order under `details.repeatableText`. Offsets count UTF-16
/// units, as senpi writes them to the shared session files.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepeatableText {
    /// Names what the text came from, in words the model can match to the earlier message: "eval cell abc".
    pub source: String,
    pub start: usize,
    pub length: usize,
    /// Index of the content block; the first when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block: Option<usize>,
}

/// The declarations in a message's `details`, which come back from the session file and are checked here.
pub fn declared_repeatable_text(details: Option<&Value>) -> Vec<RepeatableText> {
    details
        .and_then(|details| details.get("repeatableText"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|text| serde_json::from_value(text.clone()).ok())
        .collect()
}

/// The `details` a request message keeps of a custom message's: its declarations and nothing else.
pub fn repeatable_text_details(details: Option<&Value>) -> Option<Value> {
    let declared = declared_repeatable_text(details);
    (!declared.is_empty()).then(|| serde_json::json!({"repeatableText": declared}))
}

/// Sends a declared text once per request: a later copy becomes a line naming its source. Only an identical text of an
/// earlier message in `messages` counts, so a request that lost the earlier message carries the later copy in full.
///
/// Only a provider lane may call it, on the messages it is about to send, and only a lane that forwards every tool
/// result whole. Elsewhere a later step can cut or replace the earlier copy (history admission, a compaction summary,
/// a remote-compaction checkpoint) and leave the line without its text.
pub fn project_repeated_text(messages: &mut [Message]) {
    let mut shown: HashMap<String, HashSet<String>> = HashMap::new();
    for message in messages {
        let (details, is_user) = match &*message {
            Message::User(user) => (user.details.as_ref(), true),
            Message::ToolResult(result) => (result.details.as_ref(), false),
            _ => continue,
        };
        let declared = declared_repeatable_text(details);
        let Some(block) = declared.first().map(|text| text.block.unwrap_or(0)) else {
            continue;
        };
        if is_user && let Message::User(user) = message {
            user.details = None;
        }
        let Some(text) = text_of_block(message, block) else {
            continue;
        };
        if declared.iter().any(|text| text.block.unwrap_or(0) != block) {
            continue;
        }
        if let Some(projected) = project_text(text, &declared, &mut shown) {
            *text = projected;
        }
    }
}

fn project_text(
    text: &str,
    declared: &[RepeatableText],
    shown: &mut HashMap<String, HashSet<String>>,
) -> Option<String> {
    let mut projected = String::new();
    let mut copied = 0;
    for RepeatableText {
        source,
        start,
        length,
        ..
    } in declared
    {
        let (Some(start), Some(end)) = (
            byte_offset(text, *start),
            start
                .checked_add(*length)
                .and_then(|end| byte_offset(text, end)),
        ) else {
            continue;
        };
        if start < copied {
            continue;
        }
        let stretch = &text[start..end];
        let earlier = shown.entry(source.clone()).or_default();
        let pointer = format!("[Same output as shown above for {source}; not repeated.]");
        if earlier.contains(stretch) && pointer.len() < stretch.len() {
            projected.push_str(&text[copied..start]);
            projected.push_str(&pointer);
            copied = end;
        }
        earlier.insert(stretch.to_owned());
    }
    (copied > 0).then(|| {
        projected.push_str(&text[copied..]);
        projected
    })
}

/// The byte offset of a UTF-16 offset, when it falls on a character boundary inside `text`.
fn byte_offset(text: &str, utf16: usize) -> Option<usize> {
    let mut units = 0;
    for (at, character) in text.char_indices() {
        if units >= utf16 {
            return (units == utf16).then_some(at);
        }
        units += character.len_utf16();
    }
    (units == utf16).then_some(text.len())
}

fn text_of_block(message: &mut Message, index: usize) -> Option<&mut String> {
    let blocks = match message {
        Message::User(user) => match &mut user.content {
            UserContent::Text(text) => return (index == 0).then_some(text),
            UserContent::Blocks(blocks) => blocks,
        },
        Message::ToolResult(result) => &mut result.content,
        _ => return None,
    };
    match blocks.get_mut(index) {
        Some(ContentBlock::Text(text)) => Some(&mut text.text),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_ai::types::UserMessage;

    fn user(text: &str, start: usize, length: usize) -> Message {
        Message::User(UserMessage {
            content: UserContent::Text(text.into()),
            details: Some(
                serde_json::json!({"repeatableText":[{"source":"rules","start":start,"length":length}]}),
            ),
            timestamp: 0,
        })
    }
    fn text(message: &Message) -> &str {
        let Message::User(UserMessage {
            content: UserContent::Text(text),
            details: None,
            ..
        }) = message
        else {
            panic!("a user text without hints")
        };
        text
    }

    #[test]
    fn a_later_identical_copy_becomes_a_line_and_a_changed_one_stays() {
        let rules = "규칙 ".repeat(40);
        let changed = "변경 ".repeat(40);
        let units = rules.encode_utf16().count();
        let mut messages = vec![
            user(&format!("🙂 1\n{rules}"), 5, units),
            user(&format!("🙂 2\n{rules}"), 5, units),
            user(&format!("🙂 3\n{changed}"), 5, units),
        ];
        project_repeated_text(&mut messages);
        assert_eq!(text(&messages[0]), format!("🙂 1\n{rules}"));
        assert_eq!(
            text(&messages[1]),
            "🙂 2\n[Same output as shown above for rules; not repeated.]"
        );
        assert_eq!(text(&messages[2]), format!("🙂 3\n{changed}"));
    }

    #[test]
    fn a_declaration_outside_the_text_is_ignored() {
        let mut messages = vec![user("short", 0, 99), user("short", 0, 99)];
        project_repeated_text(&mut messages);
        assert_eq!(text(&messages[1]), "short");
    }
}
