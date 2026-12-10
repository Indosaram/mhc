//! Shared "may this finished turn be followed by an automatic one?" gate.
//!
//! The ulw-loop continuation, the plan continuation and the claim-receipt check all look at the
//! same thing after a turn: did it end on a clean, finished assistant answer? The payload is the
//! tail of the turn starting at the last assistant message (that message, then the tool results
//! after it), plus the host's `aborted` / `will_retry` markers from `agent_end`.

use maho_agent::types::AgentMessage;
use maho_ai::types::{AssistantMessage, AssistantStopDetails, ContentBlock, StopReason};
use regex::Regex;
use std::sync::LazyLock;

/// The part of a finished turn the gate needs.
#[derive(Clone, Debug, Default)]
pub struct TurnPayload {
    /// The last assistant message and everything after it; empty when the turn had none.
    pub messages: Vec<AgentMessage>,
    pub aborted: bool,
    pub will_retry: bool,
}

impl TurnPayload {
    /// Builds the payload from an `agent_end` event.
    pub fn from_agent_end(
        messages: &[AgentMessage],
        aborted: Option<bool>,
        will_retry: Option<bool>,
    ) -> Self {
        let start = messages
            .iter()
            .rposition(|message| message.as_assistant().is_some());
        Self {
            messages: start.map_or_else(Vec::new, |index| messages[index..].to_vec()),
            aborted: aborted.unwrap_or(false),
            will_retry: will_retry.unwrap_or(false),
        }
    }

    /// The last assistant message of the turn.
    pub fn last_assistant(&self) -> Option<&AssistantMessage> {
        self.messages
            .iter()
            .rev()
            .find_map(AgentMessage::as_assistant)
    }
}

/// Why a turn does not allow an automatic follow-up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnBlock {
    Aborted,
    WillRetry,
    NoAssistant,
    Refusal,
    Unfinished,
    AbortedTool,
}

impl TurnBlock {
    /// Short token for logs.
    pub fn token(self) -> &'static str {
        match self {
            Self::Aborted => "aborted",
            Self::WillRetry => "will-retry",
            Self::NoAssistant => "no-assistant",
            Self::Refusal => "refusal",
            Self::Unfinished => "unfinished",
            Self::AbortedTool => "aborted-tool",
        }
    }
}

static ABORT_WORD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\babort(?:ed)?\b").unwrap_or_else(|error| panic!("abort word: {error}"))
});

fn has_tool_call(message: &AssistantMessage) -> bool {
    message
        .content
        .iter()
        .any(|block| matches!(block, ContentBlock::ToolCall(_)))
}

fn is_refusal(message: &AssistantMessage) -> bool {
    matches!(
        message.stop_details,
        Some(AssistantStopDetails::Refusal { .. } | AssistantStopDetails::Sensitive)
    )
}

fn is_finished(message: &AssistantMessage) -> bool {
    match message.stop_reason {
        StopReason::Stop | StopReason::Length => true,
        StopReason::ToolUse => !has_tool_call(message),
        _ => false,
    }
}

fn block_text(content: &[ContentBlock]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `Ok(())` when the turn ended cleanly enough for an automatic follow-up.
pub fn check_turn_outcome(payload: &TurnPayload) -> Result<(), TurnBlock> {
    if payload.aborted {
        return Err(TurnBlock::Aborted);
    }
    if payload.will_retry {
        return Err(TurnBlock::WillRetry);
    }
    let Some(index) = payload
        .messages
        .iter()
        .rposition(|message| message.as_assistant().is_some())
    else {
        return Err(TurnBlock::NoAssistant);
    };
    let Some(assistant) = payload.messages[index].as_assistant() else {
        return Err(TurnBlock::NoAssistant);
    };
    if matches!(assistant.stop_reason, StopReason::Pending) {
        return Err(TurnBlock::NoAssistant);
    }
    if is_refusal(assistant) {
        return Err(TurnBlock::Refusal);
    }
    if !is_finished(assistant) {
        return Err(TurnBlock::Unfinished);
    }
    let aborted_tool = payload.messages[index + 1..]
        .iter()
        .filter_map(AgentMessage::as_tool_result)
        .any(|result| result.is_error && ABORT_WORD.is_match(&block_text(&result.content)));
    if aborted_tool {
        return Err(TurnBlock::AbortedTool);
    }
    Ok(())
}

/// Text of the assistant message's text blocks, joined by newlines.
pub fn assistant_text(message: &AssistantMessage) -> String {
    block_text(&message.content)
}
