//! Port of senpi packages/coding-agent/src/core/session-summary.ts.

use std::fmt;
use std::io::BufRead;

use serde::Deserialize;
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::Value;

use crate::session_record::{parse_entry_line, session_info_name, visible_message};

const SUMMARY_READ_BUFFER_SIZE: usize = 64 * 1024;

/// Everything a picker row needs from one session file, derived from every record in the file.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionSummary {
    pub header: Value,
    pub name: Option<String>,
    pub first_user_message: String,
    pub message_count: usize,
    pub last_activity_time: Option<i64>,
    pub all_messages_text: String,
    pub repository_identity: Option<Value>,
}

#[derive(Default)]
struct SummaryAccumulator {
    header: Option<Value>,
    name: Option<String>,
    first_user_message: String,
    message_count: usize,
    last_activity_time: Option<i64>,
    texts: Vec<String>,
    repository_identity: Option<Value>,
}

/// Streaming single-pass decoder for one non-header JSONL line. Skips large fields (`toolResult`
/// payloads, base64 images, thinking blocks, tool call arguments) via `IgnoredAny` so scanning
/// multi-gigabyte session directories never builds full `serde_json::Value` trees for discarded
/// records.
enum FastLineRecord {
    RepositoryIdentity(Option<Value>),
    SessionInfo(Option<String>),
    Message {
        visible: Option<(String, String, Option<i64>)>,
    },
    Other,
}

struct MessageContentExtractor {
    collect_text: bool,
}

impl<'de> de::DeserializeSeed<'de> for MessageContentExtractor {
    type Value = String;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        if !self.collect_text {
            let _ = IgnoredAny::deserialize(deserializer)?;
            return Ok(String::new());
        }
        deserializer.deserialize_any(ContentVisitor)
    }
}

struct ContentVisitor;

impl<'de> Visitor<'de> for ContentVisitor {
    type Value = String;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("message content string or block array")
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
        Ok(value.to_owned())
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
        Ok(value)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut parts = Vec::new();
        while let Some(block) = seq.next_element::<ContentTextBlock>()? {
            if let Some(text) = block.text {
                parts.push(text);
            }
        }
        Ok(parts.join(" "))
    }

    fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
        Ok(String::new())
    }
    fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
        Ok(String::new())
    }
    fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
        Ok(String::new())
    }
    fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
        Ok(String::new())
    }
    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(String::new())
    }
    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(String::new())
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(String::new())
    }
}

struct ContentTextBlock {
    text: Option<String>,
}

impl<'de> de::Deserialize<'de> for ContentTextBlock {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct BlockVisitor;
        impl<'de> Visitor<'de> for BlockVisitor {
            type Value = ContentTextBlock;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("content block")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut kind: Option<String> = None;
                let mut text: Option<String> = None;
                let mut skipped_text = false;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "type" => {
                            kind = match map.next_value::<Value>()? {
                                Value::String(value) => Some(value),
                                _ => None,
                            };
                            if skipped_text && kind.as_deref() == Some("text") {
                                return Err(de::Error::custom("duplicate type after skipped text"));
                            }
                        }
                        "text" if kind.as_deref().is_none_or(|kind| kind == "text") => {
                            text = match map.next_value::<Value>()? {
                                Value::String(value) => Some(value),
                                _ => None,
                            };
                        }
                        "text" => {
                            skipped_text = true;
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(ContentTextBlock {
                    text: (kind.as_deref() == Some("text")).then_some(text).flatten(),
                })
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(ContentTextBlock { text: None })
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(ContentTextBlock { text: None })
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(ContentTextBlock { text: None })
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(ContentTextBlock { text: None })
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(ContentTextBlock { text: None })
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(ContentTextBlock { text: None })
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(ContentTextBlock { text: None })
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(ContentTextBlock { text: None })
            }
        }
        deserializer.deserialize_any(BlockVisitor)
    }
}

struct RawMessage {
    role: Option<String>,
    has_content: bool,
    text: String,
    timestamp: Option<i64>,
}

impl<'de> de::Deserialize<'de> for RawMessage {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MsgVisitor;
        impl<'de> Visitor<'de> for MsgVisitor {
            type Value = RawMessage;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("message object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut role: Option<String> = None;
                let mut has_content = false;
                let mut skipped_content = false;
                let mut text = String::new();
                let mut timestamp: Option<i64> = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "role" => {
                            role = match map.next_value::<Value>()? {
                                Value::String(value) => Some(value),
                                _ => None,
                            };
                            if skipped_content
                                && matches!(role.as_deref(), Some("user" | "assistant"))
                            {
                                return Err(de::Error::custom(
                                    "duplicate role after skipped content",
                                ));
                            }
                        }
                        "content" => {
                            has_content = true;
                            let collect_text = role
                                .as_deref()
                                .is_none_or(|role| role == "user" || role == "assistant");
                            if !collect_text {
                                skipped_content = true;
                            }
                            text = map.next_value_seed(MessageContentExtractor { collect_text })?;
                        }
                        "timestamp" => {
                            timestamp = match map.next_value::<Value>()? {
                                Value::Number(number) => number.as_i64(),
                                _ => None,
                            };
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(RawMessage {
                    role,
                    has_content,
                    text,
                    timestamp,
                })
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(RawMessage {
                    role: None,
                    has_content: false,
                    text: String::new(),
                    timestamp: None,
                })
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(RawMessage {
                    role: None,
                    has_content: false,
                    text: String::new(),
                    timestamp: None,
                })
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(RawMessage {
                    role: None,
                    has_content: false,
                    text: String::new(),
                    timestamp: None,
                })
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(RawMessage {
                    role: None,
                    has_content: false,
                    text: String::new(),
                    timestamp: None,
                })
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(RawMessage {
                    role: None,
                    has_content: false,
                    text: String::new(),
                    timestamp: None,
                })
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RawMessage {
                    role: None,
                    has_content: false,
                    text: String::new(),
                    timestamp: None,
                })
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RawMessage {
                    role: None,
                    has_content: false,
                    text: String::new(),
                    timestamp: None,
                })
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(RawMessage {
                    role: None,
                    has_content: false,
                    text: String::new(),
                    timestamp: None,
                })
            }
        }
        deserializer.deserialize_any(MsgVisitor)
    }
}

impl<'de> de::Deserialize<'de> for FastLineRecord {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct LineVisitor;
        impl<'de> Visitor<'de> for LineVisitor {
            type Value = FastLineRecord;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("session entry object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut kind: Option<String> = None;
                let mut custom_type: Option<String> = None;
                let mut data: Option<Value> = None;
                let mut name: Option<String> = None;
                let mut entry_timestamp: Option<String> = None;
                let mut message: Option<RawMessage> = None;
                let mut skipped_data = false;
                let mut skipped_name = false;
                let mut skipped_timestamp = false;
                let mut skipped_message = false;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "type" => {
                            kind = match map.next_value::<Value>()? {
                                Value::String(value) => Some(value),
                                _ => None,
                            };
                            if (skipped_data && kind.as_deref() == Some("custom"))
                                || (skipped_name && kind.as_deref() == Some("session_info"))
                                || ((skipped_timestamp || skipped_message)
                                    && kind.as_deref() == Some("message"))
                            {
                                return Err(de::Error::custom(
                                    "duplicate type after skipped payload",
                                ));
                            }
                        }
                        "customType" => {
                            custom_type = match map.next_value::<Value>()? {
                                Value::String(value) => Some(value),
                                _ => None,
                            };
                            if skipped_data && custom_type.as_deref() == Some("repository-identity")
                            {
                                return Err(de::Error::custom(
                                    "duplicate customType after skipped data",
                                ));
                            }
                        }
                        "data"
                            if kind.as_deref().is_none_or(|kind| kind == "custom")
                                && custom_type
                                    .as_deref()
                                    .is_none_or(|ct| ct == "repository-identity") =>
                        {
                            data = Some(map.next_value::<Value>()?);
                        }
                        "data" => {
                            skipped_data = true;
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                        "name" if kind.as_deref().is_none_or(|kind| kind == "session_info") => {
                            name = match map.next_value::<Value>()? {
                                Value::String(value) => Some(value),
                                _ => None,
                            };
                        }
                        "name" => {
                            skipped_name = true;
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                        "timestamp" if kind.as_deref().is_none_or(|kind| kind == "message") => {
                            entry_timestamp = match map.next_value::<Value>()? {
                                Value::String(value) => Some(value),
                                _ => None,
                            };
                        }
                        "timestamp" => {
                            skipped_timestamp = true;
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                        "message" if kind.as_deref().is_none_or(|kind| kind == "message") => {
                            message = Some(map.next_value::<RawMessage>()?);
                        }
                        "message" => {
                            skipped_message = true;
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                match kind.as_deref() {
                    Some("custom") if custom_type.as_deref() == Some("repository-identity") => {
                        Ok(FastLineRecord::RepositoryIdentity(data))
                    }
                    Some("session_info") => Ok(FastLineRecord::SessionInfo(
                        name.as_deref()
                            .map(str::trim)
                            .filter(|trimmed| !trimmed.is_empty())
                            .map(str::to_owned),
                    )),
                    Some("message") => {
                        let visible = message.and_then(|msg| {
                            let role = msg.role?;
                            if (role != "user" && role != "assistant") || !msg.has_content {
                                return None;
                            }
                            let time = msg.timestamp.or_else(|| {
                                entry_timestamp
                                    .as_deref()
                                    .and_then(|stamp| {
                                        chrono::DateTime::parse_from_rfc3339(stamp).ok()
                                    })
                                    .map(|parsed| parsed.timestamp_millis())
                            });
                            Some((role, msg.text, time))
                        });
                        Ok(FastLineRecord::Message { visible })
                    }
                    _ => Ok(FastLineRecord::Other),
                }
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(FastLineRecord::Other)
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(FastLineRecord::Other)
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(FastLineRecord::Other)
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(FastLineRecord::Other)
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(FastLineRecord::Other)
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(FastLineRecord::Other)
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(FastLineRecord::Other)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(FastLineRecord::Other)
            }
        }
        deserializer.deserialize_any(LineVisitor)
    }
}

/// Folds one JSONL line into the accumulator. Returns false when the first parsable record is not
/// a session header, which means the file is not a session and the caller stops reading.
fn accumulate_line(accumulator: &mut SummaryAccumulator, line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return true;
    }

    if accumulator.header.is_none() {
        let Some(entry) = parse_entry_line(trimmed) else {
            return true;
        };
        if entry.get("type").and_then(Value::as_str) != Some("session")
            || entry.get("id").and_then(Value::as_str).is_none()
        {
            return false;
        }
        accumulator.header = Some(entry);
        return true;
    }

    let Ok(record) = serde_json::from_str::<FastLineRecord>(trimmed) else {
        // Fallback safety for any non-standard structure; malformed lines still return None.
        let Some(entry) = parse_entry_line(trimmed) else {
            return true;
        };
        if entry.get("type").and_then(Value::as_str) == Some("custom")
            && entry.get("customType").and_then(Value::as_str) == Some("repository-identity")
        {
            accumulator.repository_identity = entry.get("data").cloned();
            return true;
        }
        if let Some(info_name) = session_info_name(&entry) {
            accumulator.name = info_name;
            return true;
        }
        if entry.get("type").and_then(Value::as_str) != Some("message") {
            return true;
        }
        accumulator.message_count += 1;
        let Some(visible) = visible_message(&entry) else {
            return true;
        };
        if let Some(time) = visible.time {
            accumulator.last_activity_time =
                Some(accumulator.last_activity_time.unwrap_or(0).max(time));
        }
        if visible.text.is_empty() {
            return true;
        }
        if accumulator.first_user_message.is_empty() && visible.role == "user" {
            accumulator.first_user_message = visible.text.clone();
        }
        accumulator.texts.push(visible.text);
        return true;
    };

    match record {
        FastLineRecord::RepositoryIdentity(data) => {
            accumulator.repository_identity = data;
        }
        FastLineRecord::SessionInfo(info_name) => {
            accumulator.name = info_name;
        }
        FastLineRecord::Message { visible } => {
            accumulator.message_count += 1;
            if let Some((role, text, time)) = visible {
                if let Some(time) = time {
                    accumulator.last_activity_time =
                        Some(accumulator.last_activity_time.unwrap_or(0).max(time));
                }
                if !text.is_empty() {
                    if accumulator.first_user_message.is_empty() && role == "user" {
                        accumulator.first_user_message = text.clone();
                    }
                    accumulator.texts.push(text);
                }
            }
        }
        FastLineRecord::Other => {}
    }
    true
}

/// Streams one session file line by line and folds it into an exact summary. A file whose first
/// record is not a session header, or that cannot be read, yields None.
pub fn read_session_summary(file_path: &str) -> Option<SessionSummary> {
    let file = std::fs::File::open(file_path).ok()?;
    let mut reader = std::io::BufReader::with_capacity(SUMMARY_READ_BUFFER_SIZE, file);
    let mut accumulator = SummaryAccumulator::default();
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        match reader.read_until(b'\n', &mut buffer) {
            Ok(0) => break,
            Ok(_) => {
                let line = std::str::from_utf8(&buffer).ok()?;
                if !accumulate_line(&mut accumulator, line) {
                    return None;
                }
            }
            Err(_) => return None,
        }
    }
    let header = accumulator.header?;
    Some(SessionSummary {
        header,
        name: accumulator.name,
        first_user_message: accumulator.first_user_message,
        message_count: accumulator.message_count,
        last_activity_time: accumulator.last_activity_time,
        all_messages_text: accumulator.texts.join(" "),
        repository_identity: accumulator.repository_identity,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn write(dir: &std::path::Path, content: &str) -> String {
        let path = dir.join("session.jsonl");
        std::fs::write(&path, content).expect("write");
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn summarizes_a_session_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let content = [
            json!({ "type": "session", "version": 3, "id": "s1", "timestamp": "2020-01-01T00:00:00.000Z", "cwd": "/w" }).to_string(),
            json!({ "type": "message", "message": { "role": "user", "content": [{ "type": "text", "text": "hello" }], "timestamp": 10 } }).to_string(),
            json!({ "type": "message", "message": { "role": "assistant", "content": "world", "timestamp": 20 } }).to_string(),
            json!({ "type": "session_info", "name": "named" }).to_string(),
        ]
        .join("\n");
        let summary = read_session_summary(&write(tmp.path(), &content)).expect("summary");
        assert_eq!(summary.name.as_deref(), Some("named"));
        assert_eq!(summary.first_user_message, "hello");
        assert_eq!(summary.message_count, 2);
        assert_eq!(summary.last_activity_time, Some(20));
        assert_eq!(summary.all_messages_text, "hello world");
    }

    #[test]
    fn a_file_that_does_not_start_with_a_session_header_is_none() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let content =
            json!({ "type": "message", "message": { "role": "user", "content": "x" } }).to_string();
        assert!(read_session_summary(&write(tmp.path(), &content)).is_none());
    }

    #[test]
    fn a_missing_file_is_none() {
        assert!(read_session_summary("/definitely/not/here.jsonl").is_none());
    }

    #[test]
    fn the_first_user_message_wins_even_out_of_order() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let content = [
            json!({ "type": "session", "id": "s1" }).to_string(),
            json!({ "type": "message", "message": { "role": "assistant", "content": "first", "timestamp": 5 } }).to_string(),
            json!({ "type": "message", "message": { "role": "user", "content": "second", "timestamp": 1 } }).to_string(),
        ]
        .join("\n");
        let summary = read_session_summary(&write(tmp.path(), &content)).expect("summary");
        assert_eq!(summary.first_user_message, "second");
        assert_eq!(summary.last_activity_time, Some(5));
    }

    #[test]
    fn captures_the_latest_repository_identity_record() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let content = [
            json!({ "type": "session", "id": "s1" }).to_string(),
            json!({ "type": "custom", "customType": "repository-identity", "data": { "rootCommits": ["0123456789012345678901234567890123456789"], "originUrl": "https://example/repo" } }).to_string(),
            json!({ "type": "custom", "customType": "repository-identity", "data": { "rootCommits": ["later"] } }).to_string(),
        ].join("\n");
        let summary = read_session_summary(&write(tmp.path(), &content)).expect("summary");
        assert_eq!(
            summary.repository_identity,
            Some(json!({ "rootCommits": ["later"] }))
        );
    }

    #[test]
    fn streaming_decoder_counts_tool_results_and_handles_reordered_keys() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let content = [
            json!({ "type": "session", "id": "s1", "cwd": "/w" }).to_string(),
            // content before role in JSON key order
            r#"{"type":"message","message":{"content":[{"text":"asked","type":"text"},{"type":"image","data":"AAAA"}],"role":"user","timestamp":10}}"#.to_owned(),
            // toolResult counts toward message_count but contributes no visible text or activity time
            json!({ "type": "message", "message": { "role": "toolResult", "content": [{ "type": "text", "text": "HUGE_TOOL_OUTPUT_IGNORED" }], "timestamp": 999 } }).to_string(),
            // malformed line is skipped without aborting
            "{not-valid-json".to_owned(),
            // assistant with thinking + toolCall + text
            json!({ "type": "message", "message": { "role": "assistant", "content": [{ "type": "thinking", "thinking": "secret" }, { "type": "text", "text": "answered" }], "timestamp": 25 } }).to_string(),
        ]
        .join("\n");
        let summary = read_session_summary(&write(tmp.path(), &content)).expect("summary");
        assert_eq!(summary.message_count, 3);
        assert_eq!(summary.first_user_message, "asked");
        assert_eq!(summary.all_messages_text, "asked answered");
        assert_eq!(summary.last_activity_time, Some(25));
    }

    #[test]
    fn streaming_decoder_falls_back_on_duplicate_keys_matching_value_last_key_wins() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let content = [
            json!({ "type": "session", "id": "s1", "cwd": "/w" }).to_string(),
            // Duplicate "role": toolResult skips content on first pass, then later "role":"user"
            // triggers fallback to Value decoding so last-key-wins semantics are preserved.
            r#"{"type":"message","message":{"role":"toolResult","content":"recovered","role":"user","timestamp":42}}"#.to_owned(),
        ]
        .join("\n");
        let summary = read_session_summary(&write(tmp.path(), &content)).expect("summary");
        assert_eq!(summary.message_count, 1);
        assert_eq!(summary.first_user_message, "recovered");
        assert_eq!(summary.all_messages_text, "recovered");
        assert_eq!(summary.last_activity_time, Some(42));
    }

    #[test]
    fn streaming_decoder_matches_reference_value_accumulator_on_edge_cases() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let lines = vec![
            json!({ "type": "session", "id": "diff-1", "cwd": "/repo", "timestamp": "2026-01-01T00:00:00Z" }).to_string(),
            // Duplicate keys across entry, message, and content block
            r#"{"type":"custom","customType":"other","data":{"rootCommits":["r1"]},"customType":"repository-identity"}"#.to_owned(),
            r#"{"type":"other","name":"  Named  ","type":"session_info"}"#.to_owned(),
            r#"{"type":"session_info","name":"   "}"#.to_owned(),
            r#"{"type":"session_info","name":"Final Name"}"#.to_owned(),
            r#"{"type":"message","timestamp":"2026-01-02T00:00:00Z","message":{"role":"user","content":[{"type":"image","text":"hello","type":"text"}]}}"#.to_owned(),
            r#"{"type":"message","message":{"role":"assistant","content":null,"timestamp":12345}}"#.to_owned(),
            r#"{"type":"message","message":{"role":"assistant","timestamp":99999}}"#.to_owned(),
            r#"{"type":"message","message":{"role":"toolResult","content":"ignored","timestamp":888888}}"#.to_owned(),
            r#"{"type":"message","message":{"role":"assistant","content":"reply","timestamp":123.5}}"#.to_owned(),
            "not json at all".to_owned(),
        ];
        let content = lines.join("\n");
        let actual = read_session_summary(&write(tmp.path(), &content)).expect("streaming summary");

        // Reference Value-based fold matching the original implementation
        let mut expected = SummaryAccumulator::default();
        for line in &lines {
            let Some(entry) = parse_entry_line(line) else {
                continue;
            };
            if expected.header.is_none() {
                expected.header = Some(entry);
                continue;
            }
            if entry.get("type").and_then(Value::as_str) == Some("custom")
                && entry.get("customType").and_then(Value::as_str) == Some("repository-identity")
            {
                expected.repository_identity = entry.get("data").cloned();
                continue;
            }
            if let Some(info_name) = session_info_name(&entry) {
                expected.name = info_name;
                continue;
            }
            if entry.get("type").and_then(Value::as_str) != Some("message") {
                continue;
            }
            expected.message_count += 1;
            let Some(visible) = visible_message(&entry) else {
                continue;
            };
            if let Some(time) = visible.time {
                expected.last_activity_time =
                    Some(expected.last_activity_time.unwrap_or(0).max(time));
            }
            if visible.text.is_empty() {
                continue;
            }
            if expected.first_user_message.is_empty() && visible.role == "user" {
                expected.first_user_message = visible.text.clone();
            }
            expected.texts.push(visible.text);
        }
        let expected_summary = SessionSummary {
            header: expected.header.expect("header"),
            name: expected.name,
            first_user_message: expected.first_user_message,
            message_count: expected.message_count,
            last_activity_time: expected.last_activity_time,
            all_messages_text: expected.texts.join(" "),
            repository_identity: expected.repository_identity,
        };
        assert_eq!(actual, expected_summary);
    }
}
