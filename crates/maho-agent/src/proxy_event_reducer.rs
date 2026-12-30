//! Port of senpi `packages/agent/src/proxy-event-reducer.ts`.

use std::collections::BTreeMap;

use maho_ai::types::{
    AssistantMessage, AssistantMessageEvent, ContentBlock, DoneReason, ErrorReason, StopReason,
    TextContent, ThinkingContent, ToolCall,
};
use maho_ai::utils::json_parse::{parse_streaming_json, should_reparse_streaming_json};
use serde_json::Map;

use crate::proxy::ProxyAssistantMessageEvent;

/// Accumulated raw tool-call JSON and the byte length at the last streaming parse.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PartialToolJson {
    pub raw: String,
    pub parsed_len: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ProxyEventError {
    pub message: String,
}

fn ensure_block(content: &mut Vec<ContentBlock>, index: usize) {
    while content.len() <= index {
        content.push(ContentBlock::Text(TextContent::default()));
    }
}

fn set_raw_arguments(
    partial: &mut AssistantMessage,
    content_index: usize,
    partial_json: &mut BTreeMap<usize, PartialToolJson>,
    raw: String,
) -> Result<(), ProxyEventError> {
    let invalid = || ProxyEventError {
        message: "Received tool argument update for non-toolCall content".to_owned(),
    };
    let content = partial.content.get_mut(content_index).ok_or_else(invalid)?;
    let ContentBlock::ToolCall(tool_call) = content else {
        return Err(invalid());
    };
    let parsed = parse_streaming_json(Some(&raw));
    tool_call.arguments = parsed.as_object().cloned().unwrap_or_default();
    let parsed_len = raw.len();
    partial_json.insert(content_index, PartialToolJson { raw, parsed_len });
    Ok(())
}

/// Finalizes any pending throttled tool-call JSON buffers into `partial.content` so
/// truncated, errored, or completed streams never expose stale arguments.
pub fn flush_partial_tool_arguments(
    partial: &mut AssistantMessage,
    partial_json: &mut BTreeMap<usize, PartialToolJson>,
) {
    for (content_index, state) in std::mem::take(partial_json) {
        if state.parsed_len < state.raw.len()
            && let Some(ContentBlock::ToolCall(tool_call)) = partial.content.get_mut(content_index)
        {
            let parsed = parse_streaming_json(Some(&state.raw));
            tool_call.arguments = parsed.as_object().cloned().unwrap_or_default();
        }
    }
}

/// Process a proxy event and update the partial message.
pub fn process_proxy_event(
    proxy_event: ProxyAssistantMessageEvent,
    partial: &mut AssistantMessage,
    partial_json: &mut BTreeMap<usize, PartialToolJson>,
) -> Result<Option<AssistantMessageEvent>, ProxyEventError> {
    Ok(match proxy_event {
        ProxyAssistantMessageEvent::Start => Some(AssistantMessageEvent::Start {
            partial: partial.clone(),
        }),

        ProxyAssistantMessageEvent::TextStart { content_index } => {
            ensure_block(&mut partial.content, content_index);
            partial.content[content_index] = ContentBlock::Text(TextContent::default());
            Some(AssistantMessageEvent::TextStart {
                content_index,
                partial: partial.clone(),
            })
        }

        ProxyAssistantMessageEvent::TextDelta {
            content_index,
            delta,
        } => {
            let invalid = || ProxyEventError {
                message: "Received text_delta for non-text content".to_owned(),
            };
            let content = partial.content.get_mut(content_index).ok_or_else(invalid)?;
            match content {
                ContentBlock::Text(text) => {
                    text.text.push_str(&delta);
                    Some(AssistantMessageEvent::TextDelta {
                        content_index,
                        delta,
                        partial: partial.clone(),
                    })
                }
                _ => return Err(invalid()),
            }
        }

        ProxyAssistantMessageEvent::TextEnd {
            content_index,
            content_signature,
        } => {
            let invalid = || ProxyEventError {
                message: "Received text_end for non-text content".to_owned(),
            };
            let content = partial.content.get_mut(content_index).ok_or_else(invalid)?;
            match content {
                ContentBlock::Text(text) => {
                    text.text_signature = content_signature;
                    let text = text.text.clone();
                    Some(AssistantMessageEvent::TextEnd {
                        content_index,
                        content: text,
                        partial: partial.clone(),
                    })
                }
                _ => return Err(invalid()),
            }
        }

        ProxyAssistantMessageEvent::ThinkingStart { content_index } => {
            ensure_block(&mut partial.content, content_index);
            partial.content[content_index] = ContentBlock::Thinking(ThinkingContent::default());
            Some(AssistantMessageEvent::ThinkingStart {
                content_index,
                partial: partial.clone(),
            })
        }

        ProxyAssistantMessageEvent::ThinkingDelta {
            content_index,
            delta,
        } => {
            let invalid = || ProxyEventError {
                message: "Received thinking_delta for non-thinking content".to_owned(),
            };
            let content = partial.content.get_mut(content_index).ok_or_else(invalid)?;
            match content {
                ContentBlock::Thinking(thinking) => {
                    thinking.thinking.push_str(&delta);
                    Some(AssistantMessageEvent::ThinkingDelta {
                        content_index,
                        delta,
                        partial: partial.clone(),
                    })
                }
                _ => return Err(invalid()),
            }
        }

        ProxyAssistantMessageEvent::ThinkingEnd {
            content_index,
            content_signature,
        } => {
            let invalid = || ProxyEventError {
                message: "Received thinking_end for non-thinking content".to_owned(),
            };
            let content = partial.content.get_mut(content_index).ok_or_else(invalid)?;
            match content {
                ContentBlock::Thinking(thinking) => {
                    thinking.thinking_signature = content_signature;
                    let text = thinking.thinking.clone();
                    Some(AssistantMessageEvent::ThinkingEnd {
                        content_index,
                        content: text,
                        partial: partial.clone(),
                    })
                }
                _ => return Err(invalid()),
            }
        }

        ProxyAssistantMessageEvent::ToolcallStart {
            content_index,
            id,
            tool_name,
        } => {
            ensure_block(&mut partial.content, content_index);
            partial.content[content_index] = ContentBlock::ToolCall(ToolCall {
                id,
                name: tool_name,
                arguments: Map::new(),
                incomplete: None,
                error_message: None,
                thought_signature: None,
                namespace: None,
            });
            partial_json.insert(content_index, PartialToolJson::default());
            Some(AssistantMessageEvent::ToolcallStart {
                content_index,
                partial: partial.clone(),
            })
        }

        ProxyAssistantMessageEvent::ToolcallDelta {
            content_index,
            delta,
        } => {
            let Some(ContentBlock::ToolCall(tool_call)) = partial.content.get_mut(content_index)
            else {
                return Err(ProxyEventError {
                    message: "Received toolcall_delta for non-toolCall content".to_owned(),
                });
            };
            let entry = partial_json.entry(content_index).or_default();
            entry.raw.push_str(&delta);
            let total_len = entry.raw.len();
            // PERF-DIVERGENCE(senpi packages/agent/src/proxy-event-reducer.ts): upstream clones and re-parses the whole argument buffer on every delta; this port appends in place, re-parses small buffers every delta and large ones at geometric intervals, and always finalizes on ToolcallEnd/Done/Error. Final arguments are identical.
            if should_reparse_streaming_json(total_len, entry.parsed_len) {
                entry.parsed_len = total_len;
                let parsed = parse_streaming_json(Some(&entry.raw));
                tool_call.arguments = parsed.as_object().cloned().unwrap_or_default();
            }
            Some(AssistantMessageEvent::ToolcallDelta {
                content_index,
                delta,
                partial: partial.clone(),
            })
        }

        ProxyAssistantMessageEvent::MessageToolArgumentsReset {
            content_index,
            raw_argument_prefix,
            ..
        } => {
            let Some(ContentBlock::ToolCall(_)) = partial.content.get(content_index) else {
                return Err(ProxyEventError {
                    message: "Received message_tool_arguments_reset for non-toolCall content"
                        .to_owned(),
                });
            };
            set_raw_arguments(partial, content_index, partial_json, raw_argument_prefix)?;
            None
        }

        ProxyAssistantMessageEvent::ToolcallEnd {
            content_index,
            tool_call,
        } => {
            let Some(content) = partial.content.get_mut(content_index) else {
                return Ok(None);
            };
            match content {
                ContentBlock::ToolCall(current) => {
                    let state = partial_json.remove(&content_index);
                    let tool_call = tool_call.unwrap_or_else(|| {
                        if let Some(state) = state
                            && state.parsed_len < state.raw.len()
                        {
                            let parsed = parse_streaming_json(Some(&state.raw));
                            current.arguments = parsed.as_object().cloned().unwrap_or_default();
                        }
                        current.clone()
                    });
                    partial.content[content_index] = ContentBlock::ToolCall(tool_call.clone());
                    Some(AssistantMessageEvent::ToolcallEnd {
                        content_index,
                        tool_call,
                        partial: partial.clone(),
                    })
                }
                _ => None,
            }
        }

        ProxyAssistantMessageEvent::Done {
            reason,
            usage,
            provider_thinking_level,
        } => {
            flush_partial_tool_arguments(partial, partial_json);
            partial.stop_reason = reason;
            partial.usage = usage;
            if provider_thinking_level.is_some() {
                partial.provider_thinking_level = provider_thinking_level;
            }
            Some(AssistantMessageEvent::Done {
                reason: done_reason(reason),
                message: partial.clone(),
            })
        }

        ProxyAssistantMessageEvent::Error {
            reason,
            error_message,
            error_cause,
            usage,
            provider_thinking_level,
        } => {
            flush_partial_tool_arguments(partial, partial_json);
            partial.stop_reason = error_stop_reason(reason);
            partial.error_message = error_message;
            partial.error_cause = error_cause;
            partial.usage = usage;
            if provider_thinking_level.is_some() {
                partial.provider_thinking_level = provider_thinking_level;
            }
            Some(AssistantMessageEvent::Error {
                reason,
                error: partial.clone(),
            })
        }
    })
}

fn done_reason(reason: StopReason) -> DoneReason {
    match reason {
        StopReason::Length => DoneReason::Length,
        StopReason::ToolUse => DoneReason::ToolUse,
        StopReason::Deferred => DoneReason::Deferred,
        _ => DoneReason::Stop,
    }
}

fn error_stop_reason(reason: ErrorReason) -> StopReason {
    match reason {
        ErrorReason::Aborted => StopReason::Aborted,
        ErrorReason::Error => StopReason::Error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_ai::types::Usage;
    use serde_json::{Value, json};

    fn empty_partial() -> AssistantMessage {
        AssistantMessage {
            credential_served_recently: None,
            thinking_level: None,
            provider_diagnostic: None,
            content: Vec::new(),
            api: "openai-responses".into(),
            provider: "openai".into(),
            model: "test".into(),
            response_model: None,
            response_id: None,
            provider_thinking_level: None,
            diagnostics: None,
            prompt_cache_breakpoint: None,
            prompt_cache_diagnostics: None,
            usage: Usage::default(),
            stop_reason: StopReason::Pending,
            stop_details: None,
            deferred: None,
            error_message: None,
            error_cause: None,
            abort_source: None,
            failure_source: None,
            raw_stop_reason: None,
            end_turn: None,
            timing: None,
            timestamp: 0,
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

    #[test]
    fn proxy_reducer_eager_under_8k_exact_at_256k_and_flushes_on_end_or_truncation() {
        // 1. Eager updates <= 8 KiB
        let mut partial = empty_partial();
        let mut partial_json = BTreeMap::new();
        process_proxy_event(
            ProxyAssistantMessageEvent::ToolcallStart {
                content_index: 0,
                id: "call_1".into(),
                tool_name: "write_file".into(),
            },
            &mut partial,
            &mut partial_json,
        )
        .expect("start");
        process_proxy_event(
            ProxyAssistantMessageEvent::ToolcallDelta {
                content_index: 0,
                delta: r#"{"path":"a.rs","content":"hello"#.into(),
            },
            &mut partial,
            &mut partial_json,
        )
        .expect("delta");
        match &partial.content[0] {
            ContentBlock::ToolCall(tc) => {
                assert_eq!(tc.arguments.get("path"), Some(&json!("a.rs")));
                assert_eq!(tc.arguments.get("content"), Some(&json!("hello")));
            }
            other => panic!("expected toolCall, got {other:?}"),
        }

        // 2. 256 KB streamed write_file JSON in 48-byte chunks with nested escaped quotes & CJK,
        // finalized via ToolcallEnd { tool_call: None }
        let prefix = r#"{"path":"src/한글.rs","content":""#;
        let suffix = r#""}"#;
        let unit = r#"let msg = \"hello 世界 \\\"nested\\\"\";\n"#;
        let mut payload = String::with_capacity(260 * 1024);
        payload.push_str(prefix);
        while payload.len() + suffix.len() < 256 * 1024 {
            payload.push_str(unit);
        }
        payload.push_str(suffix);
        let expected: Map<String, Value> = serde_json::from_str(&payload).expect("valid json");

        let mut partial = empty_partial();
        let mut partial_json = BTreeMap::new();
        process_proxy_event(
            ProxyAssistantMessageEvent::ToolcallStart {
                content_index: 0,
                id: "call_256k".into(),
                tool_name: "write_file".into(),
            },
            &mut partial,
            &mut partial_json,
        )
        .expect("start");
        for chunk in utf8_chunks(&payload, 48) {
            process_proxy_event(
                ProxyAssistantMessageEvent::ToolcallDelta {
                    content_index: 0,
                    delta: chunk.to_owned(),
                },
                &mut partial,
                &mut partial_json,
            )
            .expect("delta");
        }
        let end_event = process_proxy_event(
            ProxyAssistantMessageEvent::ToolcallEnd {
                content_index: 0,
                tool_call: None,
            },
            &mut partial,
            &mut partial_json,
        )
        .expect("end");
        match end_event {
            Some(AssistantMessageEvent::ToolcallEnd { tool_call, .. }) => {
                assert_eq!(tool_call.arguments, expected);
            }
            other => panic!("expected ToolcallEnd, got {other:?}"),
        }
        match &partial.content[0] {
            ContentBlock::ToolCall(tc) => assert_eq!(tc.arguments, expected),
            other => panic!("expected toolCall, got {other:?}"),
        }

        // 3. Truncated stream > 8 KiB finalized on Error/EOF without ToolcallEnd
        let mut trunc_end = 20_000.min(payload.len());
        while !payload.is_char_boundary(trunc_end) {
            trunc_end -= 1;
        }
        let truncated = &payload[..trunc_end];
        let expected_truncated = parse_streaming_json(Some(truncated))
            .as_object()
            .cloned()
            .unwrap_or_default();
        let mut partial = empty_partial();
        let mut partial_json = BTreeMap::new();
        process_proxy_event(
            ProxyAssistantMessageEvent::ToolcallStart {
                content_index: 0,
                id: "call_trunc".into(),
                tool_name: "write_file".into(),
            },
            &mut partial,
            &mut partial_json,
        )
        .expect("start");
        for chunk in utf8_chunks(truncated, 48) {
            process_proxy_event(
                ProxyAssistantMessageEvent::ToolcallDelta {
                    content_index: 0,
                    delta: chunk.to_owned(),
                },
                &mut partial,
                &mut partial_json,
            )
            .expect("delta");
        }
        flush_partial_tool_arguments(&mut partial, &mut partial_json);
        match &partial.content[0] {
            ContentBlock::ToolCall(tc) => assert_eq!(tc.arguments, expected_truncated),
            other => panic!("expected toolCall, got {other:?}"),
        }

        // 4. Malformed JSON yields empty map cleanly
        let mut partial = empty_partial();
        let mut partial_json = BTreeMap::new();
        process_proxy_event(
            ProxyAssistantMessageEvent::ToolcallStart {
                content_index: 0,
                id: "call_bad".into(),
                tool_name: "broken".into(),
            },
            &mut partial,
            &mut partial_json,
        )
        .expect("start");
        process_proxy_event(
            ProxyAssistantMessageEvent::ToolcallDelta {
                content_index: 0,
                delta: "not-valid-json{{{".into(),
            },
            &mut partial,
            &mut partial_json,
        )
        .expect("delta");
        process_proxy_event(
            ProxyAssistantMessageEvent::ToolcallEnd {
                content_index: 0,
                tool_call: None,
            },
            &mut partial,
            &mut partial_json,
        )
        .expect("end");
        match &partial.content[0] {
            ContentBlock::ToolCall(tc) => assert!(tc.arguments.is_empty()),
            other => panic!("expected toolCall, got {other:?}"),
        }
    }
}
