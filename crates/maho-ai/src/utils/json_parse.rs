//! Port of senpi packages/ai/src/utils/json-parse.ts, including the `partial-json` 0.1.7
//! parser it calls (with its default `Allow.ALL`).

use std::fmt::Write as _;

use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

fn is_valid_json_escape_byte(b: u8) -> bool {
    matches!(b, b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't')
}

fn push_escape_control_byte(out: &mut String, b: u8) {
    match b {
        0x08 => out.push_str("\\b"),
        0x0c => out.push_str("\\f"),
        b'\n' => out.push_str("\\n"),
        b'\r' => out.push_str("\\r"),
        b'\t' => out.push_str("\\t"),
        other => {
            let _ = write!(out, "\\u{:04x}", other);
        }
    }
}

/// Escapes raw control characters and invalid backslashes inside JSON strings.
// PERF-DIVERGENCE(senpi packages/ai/src/utils/json-parse.ts): upstream iterates character-by-character building a new string; this port scans UTF-8 bytes in a single pass without collecting `Vec<char>` and copies unmodified spans directly. Output is byte-for-byte identical.
pub fn repair_json(json: &str) -> String {
    let bytes = json.as_bytes();
    let mut repaired = String::with_capacity(json.len());
    let mut in_string = false;
    let mut chunk_start = 0;
    let mut index = 0;
    while index < bytes.len() {
        let b = bytes[index];
        if !in_string {
            in_string = b == b'"';
            index += 1;
        } else if b == b'"' {
            in_string = false;
            index += 1;
        } else if b == b'\\' {
            match bytes.get(index + 1).copied() {
                None => {
                    repaired.push_str(&json[chunk_start..index]);
                    repaired.push_str("\\\\");
                    index += 1;
                    chunk_start = index;
                }
                Some(b'u')
                    if bytes.len() >= index + 6
                        && bytes[index + 2..index + 6]
                            .iter()
                            .all(u8::is_ascii_hexdigit) =>
                {
                    index += 6;
                }
                Some(next) if is_valid_json_escape_byte(next) => {
                    index += 2;
                }
                Some(_) => {
                    repaired.push_str(&json[chunk_start..index]);
                    repaired.push_str("\\\\");
                    index += 1;
                    chunk_start = index;
                }
            }
        } else if b <= 0x1f {
            repaired.push_str(&json[chunk_start..index]);
            push_escape_control_byte(&mut repaired, b);
            index += 1;
            chunk_start = index;
        } else {
            index += 1;
        }
    }
    repaired.push_str(&json[chunk_start..]);
    repaired
}

pub fn parse_json_with_repair<T: DeserializeOwned>(json: &str) -> Result<T, serde_json::Error> {
    match serde_json::from_str(json) {
        Ok(value) => Ok(value),
        Err(error) => {
            let repaired = repair_json(json);
            if repaired != json {
                serde_json::from_str(&repaired)
            } else {
                Err(error)
            }
        }
    }
}

/// Buffers up to this many bytes are re-parsed on every streamed delta.
const STREAMING_REPARSE_EAGER_LEN: usize = 8192;

/// Whether a streamed argument buffer of `total_len` bytes should be re-parsed now, given the
/// length at the last parse. Small buffers re-parse every delta; large ones only after 1/8 growth,
/// which keeps total parse work linear in the final size.
pub fn should_reparse_streaming_json(total_len: usize, last_parsed_len: usize) -> bool {
    total_len <= STREAMING_REPARSE_EAGER_LEN
        || total_len.saturating_sub(last_parsed_len) >= total_len / 8
}

/// Parses possibly incomplete streamed tool-call JSON; anything unparseable yields `{}`.
pub fn parse_streaming_json(partial_json: Option<&str>) -> Value {
    let Some(partial_json) = partial_json.filter(|json| !crate::utils::js::trim(json).is_empty())
    else {
        return Value::Object(Map::new());
    };
    let or_empty = |value: Value| {
        if value.is_null() {
            Value::Object(Map::new())
        } else {
            value
        }
    };
    parse_json_with_repair::<Value>(partial_json)
        .ok()
        .or_else(|| partial_parse(partial_json).ok().map(or_empty))
        .or_else(|| partial_parse(&repair_json(partial_json)).ok().map(or_empty))
        .unwrap_or_else(|| Value::Object(Map::new()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PartialJsonError {
    Partial(String),
    Malformed(String),
}

/// `partial-json` `parse(text)` with `Allow.ALL`. JS-only values (`NaN`, `Infinity`) become
/// `null`, which is what they serialize to.
pub fn partial_parse(json: &str) -> Result<Value, PartialJsonError> {
    let trimmed = crate::utils::js::trim(json);
    if trimmed.is_empty() {
        return Err(PartialJsonError::Malformed(format!("{json} is empty")));
    }
    let mut parser = PartialParser {
        s: trimmed.chars().collect(),
        index: 0,
    };
    parser.parse_any()
}

struct PartialParser {
    s: Vec<char>,
    index: usize,
}

impl PartialParser {
    fn len(&self) -> usize {
        self.s.len()
    }

    fn at(&self, index: usize) -> Option<char> {
        self.s.get(index).copied()
    }

    /// JS `substring(a, b)`: clamped and swapped.
    fn substring(&self, a: isize, b: isize) -> String {
        let clamp = |v: isize| v.clamp(0, self.len() as isize) as usize;
        let (a, b) = (clamp(a), clamp(b));
        let (a, b) = if a > b { (b, a) } else { (a, b) };
        self.s[a..b].iter().collect()
    }

    fn last_index_of(&self, c: char) -> isize {
        self.s
            .iter()
            .rposition(|&x| x == c)
            .map_or(-1, |i| i as isize)
    }

    fn partial(&self, message: &str) -> PartialJsonError {
        PartialJsonError::Partial(format!("{message} at position {}", self.index))
    }

    fn malformed(&self, message: &str) -> PartialJsonError {
        PartialJsonError::Malformed(format!("{message} at position {}", self.index))
    }

    fn json(&self, text: &str) -> Result<Value, String> {
        serde_json::from_str(text).map_err(|e| e.to_string())
    }

    fn literal(&mut self, word: &str) -> bool {
        let word_len = word.chars().count();
        let remaining = self.len() - self.index;
        let full = self.substring(self.index as isize, (self.index + word_len) as isize) == word;
        let min_remaining = if word == "-Infinity" { 2 } else { 0 };
        if full
            || (remaining < word_len
                && remaining >= min_remaining
                && word.starts_with(
                    self.substring(self.index as isize, self.len() as isize)
                        .as_str(),
                ))
        {
            self.index += word_len;
            return true;
        }
        false
    }

    fn parse_any(&mut self) -> Result<Value, PartialJsonError> {
        self.skip_blank();
        match self.at(self.index) {
            None => Err(self.partial("Unexpected end of input")),
            Some('"') => self.parse_str(),
            Some('{') => self.parse_obj(),
            Some('[') => self.parse_arr(),
            Some(_) => {
                if self.literal("null") {
                    return Ok(Value::Null);
                }
                if self.literal("true") {
                    return Ok(Value::Bool(true));
                }
                if self.literal("false") {
                    return Ok(Value::Bool(false));
                }
                if self.literal("Infinity") || self.literal("-Infinity") || self.literal("NaN") {
                    return Ok(Value::Null);
                }
                self.parse_num()
            }
        }
    }

    fn parse_str(&mut self) -> Result<Value, PartialJsonError> {
        let start = self.index;
        let mut escape = false;
        self.index += 1;
        while self.index < self.len()
            && (self.s[self.index] != '"' || (escape && self.s[self.index - 1] == '\\'))
        {
            escape = if self.s[self.index] == '\\' {
                !escape
            } else {
                false
            };
            self.index += 1;
        }
        let escape_offset = isize::from(escape);
        if self.at(self.index) == Some('"') {
            self.index += 1;
            let text = self.substring(start as isize, self.index as isize - escape_offset);
            return self.json(&text).map_err(|e| self.malformed(&e));
        }
        let text = self.substring(start as isize, self.index as isize - escape_offset) + "\"";
        match self.json(&text) {
            Ok(value) => Ok(value),
            Err(_) => {
                let text = self.substring(start as isize, self.last_index_of('\\')) + "\"";
                self.json(&text).map_err(|e| self.malformed(&e))
            }
        }
    }

    fn parse_obj(&mut self) -> Result<Value, PartialJsonError> {
        self.index += 1;
        self.skip_blank();
        let mut object = Map::new();
        while self.at(self.index) != Some('}') {
            self.skip_blank();
            if self.index >= self.len() {
                return Ok(Value::Object(object));
            }
            let Ok(key) = self.parse_str() else {
                return Ok(Value::Object(object));
            };
            let key = match key {
                Value::String(key) => key,
                other => other.to_string(),
            };
            self.skip_blank();
            self.index += 1;
            match self.parse_any() {
                Ok(value) => {
                    object.insert(key, value);
                }
                Err(_) => return Ok(Value::Object(object)),
            }
            self.skip_blank();
            if self.at(self.index) == Some(',') {
                self.index += 1;
            }
        }
        self.index += 1;
        Ok(Value::Object(object))
    }

    fn parse_arr(&mut self) -> Result<Value, PartialJsonError> {
        self.index += 1;
        let mut array = Vec::new();
        while self.at(self.index) != Some(']') {
            match self.parse_any() {
                Ok(value) => array.push(value),
                Err(_) => return Ok(Value::Array(array)),
            }
            self.skip_blank();
            if self.at(self.index) == Some(',') {
                self.index += 1;
            }
        }
        self.index += 1;
        Ok(Value::Array(array))
    }

    fn parse_num(&mut self) -> Result<Value, PartialJsonError> {
        if self.index == 0 {
            let whole: String = self.s.iter().collect();
            if whole == "-" {
                return Err(self.malformed("Not sure what '-' is"));
            }
            return match self.json(&whole) {
                Ok(value) => Ok(value),
                Err(error) => {
                    let head = self.substring(0, self.last_index_of('e'));
                    self.json(&head).map_err(|_| self.malformed(&error))
                }
            };
        }
        let start = self.index;
        if self.at(self.index) == Some('-') {
            self.index += 1;
        }
        while self.at(self.index).is_some_and(|c| !",]}".contains(c)) {
            self.index += 1;
        }
        let text = self.substring(start as isize, self.index as isize);
        match self.json(&text) {
            Ok(value) => Ok(value),
            Err(_) if text == "-" => Err(self.partial("Not sure what '-' is")),
            Err(_) => {
                let head = self.substring(start as isize, self.last_index_of('e'));
                self.json(&head).map_err(|e| self.malformed(&e))
            }
        }
    }

    fn skip_blank(&mut self) {
        while self
            .at(self.index)
            .is_some_and(|c| matches!(c, ' ' | '\n' | '\r' | '\t'))
        {
            self.index += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn repairs_control_characters_and_bad_escapes() {
        assert_eq!(
            repair_json("{\"a\":\"x\ny\\q\\u00e9\"}"),
            "{\"a\":\"x\\ny\\\\q\\u00e9\"}"
        );
        let value: Value = parse_json_with_repair("{\"path\":\"C:\\dir\ttab\"}").expect("repaired");
        assert_eq!(value, json!({"path": "C:\\dir\ttab"}));
        assert!(parse_json_with_repair::<Value>("{").is_err());
    }

    #[test]
    fn repair_json_escapes_backslash_before_non_hex_u() {
        assert_eq!(repair_json(r#"{"p": "C:\users"}"#), r#"{"p": "C:\\users"}"#);
        let value: Value = parse_json_with_repair(r#"{"p": "C:\users"}"#).expect("repaired");
        assert_eq!(value, json!({"p": "C:\\users"}));
    }

    #[test]
    fn streaming_json_parses_partial_prefixes() {
        assert_eq!(parse_streaming_json(None), json!({}));
        assert_eq!(parse_streaming_json(Some("  ")), json!({}));
        assert_eq!(
            parse_streaming_json(Some(r#"{"a": 1, "b": "hel"#)),
            json!({"a": 1, "b": "hel"})
        );
        assert_eq!(
            parse_streaming_json(Some(r#"{"a": [1, 2, {"c": tr"#)),
            json!({"a": [1, 2, {"c": true}]})
        );
        assert_eq!(parse_streaming_json(Some(r#"{"a": 12"#)), json!({"a": 12}));
        assert_eq!(
            parse_streaming_json(Some(r#"{"a": "x\u12"#)),
            json!({"a": "x"})
        );
        // senpi fe8c564b: an unterminated string with a raw newline yields {}; the closed one repairs.
        assert_eq!(
            parse_streaming_json(Some("{\"a\": \"line\nbreak")),
            json!({})
        );
        assert_eq!(
            parse_streaming_json(Some("{\"a\": \"line\nbreak\"}")),
            json!({"a": "line\nbreak"})
        );
        assert_eq!(parse_streaming_json(Some(r#"{"k"#)), json!({}));
        // senpi fe8c564b: `parseJsonWithRepair` succeeds on "null" and its result is returned
        // as-is (only the partial-json fallback path defaults nullish results to {}).
        assert_eq!(parse_streaming_json(Some("null")), Value::Null);
    }

    #[test]
    fn reparse_throttle_is_eager_for_small_buffers_and_geometric_for_large() {
        assert!(should_reparse_streaming_json(1, 0));
        assert!(should_reparse_streaming_json(8192, 8191));
        assert!(!should_reparse_streaming_json(8193, 8192));
        assert!(!should_reparse_streaming_json(80_000, 79_000));
        assert!(should_reparse_streaming_json(80_000, 70_000));
    }

    #[test]
    fn repair_json_handles_utf8_cjk_nested_quotes_and_control_bytes() {
        let input = "{\"msg\":\"안녕 \\\"세계\\\" \\n\\t\\\\path\\q\\u00e9\\u12\n\r\t\u{0001}\",\"end\":\"\\\"}";
        let repaired = repair_json(input);
        assert_eq!(
            repaired,
            "{\"msg\":\"안녕 \\\"세계\\\" \\n\\t\\\\path\\\\q\\u00e9\\\\u12\\n\\r\\t\\u0001\",\"end\":\"\\\"}"
        );
        // Trailing lone backslash inside an unterminated string.
        assert_eq!(repair_json("{\"k\":\"한글\\"), "{\"k\":\"한글\\\\");
        // Control whitespace outside strings is untouched.
        assert_eq!(
            repair_json("{\n\t\"a\": \"b\"\r\n}"),
            "{\n\t\"a\": \"b\"\r\n}"
        );
    }

    #[test]
    fn partial_parse_errors() {
        assert!(matches!(
            partial_parse("-"),
            Err(PartialJsonError::Malformed(_))
        ));
        assert!(matches!(partial_parse("\"abc"), Ok(Value::String(s)) if s == "abc"));
        assert_eq!(partial_parse("[1, -"), Ok(json!([1])));
    }

    #[test]
    #[ignore]
    fn bench_streaming_toolargs_reparse() {
        use std::time::Instant;

        use crate::api::devin_agent::r#gen::cascade_pb::{ChatToolCall, GetChatMessageResponse};
        use crate::api::devin_agent::stream_state::{
            apply_devin_response, create_devin_stream_state, finalize_blocks,
        };
        use crate::tool_call_middleware::stream_wrapper_shared::{
            StreamMessageProjection, StreamMessageProjectionOptions,
        };
        use crate::tool_call_middleware::types::StreamParserEvent;
        use crate::types::{AssistantMessage, ContentBlock, StopReason, Usage};
        use crate::utils::event_stream::AssistantMessageEventStream;

        fn make_write_file_json(target_bytes: usize) -> String {
            let prefix = r#"{"path":"src/generated.rs","content":""#;
            let suffix = r#""}"#;
            let line = r#"let msg = \"hello 世界\";\n"#;
            let mut body = String::with_capacity(target_bytes + 64);
            body.push_str(prefix);
            while body.len() + suffix.len() < target_bytes {
                body.push_str(line);
            }
            body.push_str(suffix);
            body
        }

        fn empty_msg() -> AssistantMessage {
            AssistantMessage {
                error_cause: None,
                prompt_cache_breakpoint: None,
                prompt_cache_diagnostics: None,
                thinking_level: None,
                provider_diagnostic: None,
                content: Vec::new(),
                api: "openai-completions".into(),
                provider: "openai".into(),
                model: "m".into(),
                response_model: None,
                response_id: None,
                provider_thinking_level: None,
                diagnostics: None,
                usage: Usage::default(),
                stop_reason: StopReason::Pending,
                stop_details: None,
                deferred: None,
                error_message: None,
                abort_source: None,
                raw_stop_reason: None,
                end_turn: None,
                timestamp: 0,
                failure_source: None,
                credential_served_recently: None,
                timing: None,
            }
        }

        fn utf8_chunks(s: &str, step: usize) -> Vec<&str> {
            let mut out = Vec::new();
            let mut start = 0;
            while start < s.len() {
                let mut end = (start + step).min(s.len());
                while end < s.len() && !s.is_char_boundary(end) {
                    end += 1;
                }
                out.push(&s[start..end]);
                start = end;
            }
            out
        }

        fn repair_json_before_vec_char(json: &str) -> String {
            let chars: Vec<char> = json.chars().collect();
            let mut repaired = String::with_capacity(json.len());
            let mut in_string = false;
            let mut index = 0;
            while index < chars.len() {
                let c = chars[index];
                if !in_string {
                    repaired.push(c);
                    in_string = c == '"';
                } else if c == '"' {
                    repaired.push(c);
                    in_string = false;
                } else if c == '\\' {
                    match chars.get(index + 1).copied() {
                        None => repaired.push_str("\\\\"),
                        Some('u')
                            if chars.len() >= index + 6
                                && chars[index + 2..index + 6]
                                    .iter()
                                    .all(char::is_ascii_hexdigit) =>
                        {
                            repaired.push_str("\\u");
                            repaired.extend(&chars[index + 2..index + 6]);
                            index += 5;
                        }
                        Some(next)
                            if matches!(next, '"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't') =>
                        {
                            repaired.push('\\');
                            repaired.push(next);
                            index += 1;
                        }
                        Some(_) => repaired.push_str("\\\\"),
                    }
                } else if (c as u32) <= 0x1f {
                    match c {
                        '\u{8}' => repaired.push_str("\\b"),
                        '\u{c}' => repaired.push_str("\\f"),
                        '\n' => repaired.push_str("\\n"),
                        '\r' => repaired.push_str("\\r"),
                        '\t' => repaired.push_str("\\t"),
                        other => repaired.push_str(&format!("\\u{:04x}", other as u32)),
                    }
                } else {
                    repaired.push(c);
                }
                index += 1;
            }
            repaired
        }

        fn parse_streaming_json_before(partial_json: &str) -> Value {
            let trimmed = crate::utils::js::trim(partial_json);
            if trimmed.is_empty() {
                return Value::Object(Map::new());
            }
            let or_empty = |value: Value| {
                if value.is_null() {
                    Value::Object(Map::new())
                } else {
                    value
                }
            };
            serde_json::from_str::<Value>(partial_json)
                .ok()
                .or_else(|| {
                    let repaired = repair_json_before_vec_char(partial_json);
                    if repaired != partial_json {
                        serde_json::from_str::<Value>(&repaired).ok()
                    } else {
                        None
                    }
                })
                .or_else(|| partial_parse(partial_json).ok().map(or_empty))
                .or_else(|| {
                    partial_parse(&repair_json_before_vec_char(partial_json))
                        .ok()
                        .map(or_empty)
                })
                .unwrap_or_else(|| Value::Object(Map::new()))
        }

        let sizes = [32 * 1024, 128 * 1024, 256 * 1024, 512 * 1024];
        for size in sizes {
            let payload = make_write_file_json(size);
            let chunks = utf8_chunks(&payload, 64);
            let expected: serde_json::Map<String, Value> =
                serde_json::from_str(&payload).expect("valid json");

            // BEFORE: unthrottled parse_streaming_json on every 64B delta (pre-fix behavior)
            let tb = Instant::now();
            let mut raw = String::new();
            let mut last_val = Value::Object(Map::new());
            for chunk in &chunks {
                raw.push_str(chunk);
                last_val = parse_streaming_json_before(&raw);
            }
            let before_ms = tb.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(last_val.as_object(), Some(&expected));

            // AFTER 1: StreamMessageProjection (stream_wrapper_shared.rs)
            let t0 = Instant::now();
            let stream = AssistantMessageEventStream::assistant();
            let mut projection = StreamMessageProjection::new(
                stream,
                empty_msg(),
                StreamMessageProjectionOptions::default(),
            );
            projection.project_parser_events(&[StreamParserEvent::ToolcallStart {
                index: 0,
                name: "write_file".into(),
                id: "call_1".into(),
            }]);
            for chunk in &chunks {
                projection.project_parser_events(&[StreamParserEvent::ToolcallDelta {
                    index: 0,
                    arguments_delta: (*chunk).to_owned(),
                }]);
            }
            projection.project_parser_events(&[StreamParserEvent::ToolcallEnd {
                index: 0,
                name: "write_file".into(),
                id: "call_1".into(),
                arguments: expected.clone(),
                incomplete: false,
                error_message: None,
            }]);
            let sws_ms = t0.elapsed().as_secs_f64() * 1000.0;

            // AFTER 2: Devin stream_state.rs
            let t1 = Instant::now();
            let stream = AssistantMessageEventStream::assistant();
            let mut out = empty_msg();
            let mut state = create_devin_stream_state();
            for (i, chunk) in chunks.iter().enumerate() {
                let msg = GetChatMessageResponse {
                    delta_tool_calls: vec![ChatToolCall {
                        id: if i == 0 {
                            "call_1".into()
                        } else {
                            String::new()
                        },
                        name: if i == 0 {
                            "write_file".into()
                        } else {
                            String::new()
                        },
                        arguments_json: (*chunk).to_owned(),
                        ..Default::default()
                    }],
                    ..Default::default()
                };
                apply_devin_response(&msg, &mut out, &stream, &mut state);
            }
            finalize_blocks(&mut out, &stream, &mut state);
            let devin_ms = t1.elapsed().as_secs_f64() * 1000.0;
            match &out.content[0] {
                ContentBlock::ToolCall(tc) => assert_eq!(tc.arguments, expected),
                other => panic!("expected tool call, got {other:?}"),
            }

            // repair_json BEFORE vs AFTER x50 iterations
            let tr0 = Instant::now();
            let mut acc_before = 0usize;
            for _ in 0..50 {
                acc_before += repair_json_before_vec_char(&payload).len();
            }
            let repair_before_ms = tr0.elapsed().as_secs_f64() * 1000.0;

            let tr1 = Instant::now();
            let mut acc_after = 0usize;
            for _ in 0..50 {
                acc_after += repair_json(&payload).len();
            }
            let repair_after_ms = tr1.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(acc_before, acc_after);

            println!(
                "BENCH size={}KB chunks={} before_unthrottled={:.2}ms after_sws={:.2}ms ({:.1}x) after_devin={:.2}ms ({:.1}x) repair_x50={:.2}ms->{:.2}ms ({:.1}x)",
                size / 1024,
                chunks.len(),
                before_ms,
                sws_ms,
                before_ms / sws_ms.max(0.001),
                devin_ms,
                before_ms / devin_ms.max(0.001),
                repair_before_ms,
                repair_after_ms,
                repair_before_ms / repair_after_ms.max(0.001),
            );
        }
    }
}
