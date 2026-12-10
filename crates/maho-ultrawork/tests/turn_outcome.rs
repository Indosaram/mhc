//! Given/when/then tests for the shared turn-outcome gate (spec §3.2 step 1).

use maho_agent::types::AgentMessage;
use maho_ai::types::{
    AssistantMessage, AssistantStopDetails, ContentBlock, Message, StopReason, TextContent,
    ToolResultMessage,
};
use maho_ultrawork::turn_outcome::{check_turn_outcome, TurnBlock, TurnPayload};
use serde_json::json;
use std::sync::Arc;

fn assistant(stop: &str) -> AssistantMessage {
    serde_json::from_value(json!({
        "content": [{"type": "text", "text": "All set."}],
        "api": "faux", "provider": "faux", "model": "faux",
        "usage": {"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,
            "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},
        "stopReason": stop, "timestamp": 0
    }))
    .expect("assistant message")
}

fn wrap(message: AssistantMessage) -> AgentMessage {
    Message::Assistant(Arc::new(message)).into()
}

fn tool_error(text: &str) -> AgentMessage {
    Message::ToolResult(ToolResultMessage {
        tool_call_id: "call-1".into(),
        tool_name: "bash".into(),
        content: vec![ContentBlock::Text(TextContent {
            text: text.into(),
            audience: None,
            text_signature: None,
        })],
        details: None,
        usage: None,
        nested_calls: None,
        added_tool_names: None,
        is_error: true,
        timestamp: 0,
    })
    .into()
}

fn payload(messages: Vec<AgentMessage>, aborted: bool, will_retry: bool) -> TurnPayload {
    TurnPayload::from_agent_end(&messages, Some(aborted), Some(will_retry))
}

#[test]
fn clean_stop_allows_a_follow_up() {
    // Given a turn ending on a plain stop, when the gate runs, then it allows a follow-up.
    assert_eq!(
        check_turn_outcome(&payload(vec![wrap(assistant("stop"))], false, false)),
        Ok(())
    );
}

#[test]
fn aborted_retrying_and_errored_turns_are_blocked() {
    let clean = vec![wrap(assistant("stop"))];
    assert_eq!(
        check_turn_outcome(&payload(clean.clone(), true, false)),
        Err(TurnBlock::Aborted)
    );
    assert_eq!(
        check_turn_outcome(&payload(clean, false, true)),
        Err(TurnBlock::WillRetry)
    );
    assert_eq!(
        check_turn_outcome(&payload(vec![wrap(assistant("error"))], false, false)),
        Err(TurnBlock::Unfinished)
    );
    assert_eq!(
        check_turn_outcome(&payload(Vec::new(), false, false)),
        Err(TurnBlock::NoAssistant)
    );
}

#[test]
fn refusal_details_block_even_on_a_plain_stop() {
    let mut refused = assistant("stop");
    refused.stop_details = Some(AssistantStopDetails::Sensitive);
    assert_eq!(
        check_turn_outcome(&payload(vec![wrap(refused)], false, false)),
        Err(TurnBlock::Refusal)
    );
}

#[test]
fn tool_use_without_tool_calls_counts_as_finished() {
    assert_eq!(
        check_turn_outcome(&payload(vec![wrap(assistant("toolUse"))], false, false)),
        Ok(())
    );
}

#[test]
fn an_aborted_tool_error_after_the_answer_blocks() {
    let messages = vec![
        wrap(assistant("stop")),
        tool_error("Operation aborted by the user"),
    ];
    assert_eq!(
        check_turn_outcome(&payload(messages, false, false)),
        Err(TurnBlock::AbortedTool)
    );
    let unrelated = vec![wrap(assistant("stop")), tool_error("abortion-free failure")];
    assert_eq!(
        check_turn_outcome(&payload(unrelated, false, false)),
        Ok(())
    );
}
