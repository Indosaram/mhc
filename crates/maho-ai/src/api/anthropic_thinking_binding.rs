//! Port of senpi packages/ai/src/api/anthropic-thinking-binding.ts (senpi#5587): the same-model
//! rebuild without replayed signed thinking.
//!
//! A signed `thinking` block is bound to the conversation prefix it was minted under. History that
//! carries a block from another prefix (a restored or transplanted transcript, a route that served an
//! earlier turn from another account) is refused before the first token, and because the block is
//! stored in the session every replay repeats the refusal. On that 400 the request is rebuilt once,
//! on the same model, without the replayed signed thinking; user text, tool calls and tool results
//! are untouched. The removed turns are remembered per session, base URL and model, so later turns
//! stay consistent with the prefix the retry was answered under and do not hit the 400 again.
//!
//! The binding-control request layer (`block_binding` on every Claude request that replays signed
//! thinking) is only sent for `supportsMidConvoEffort` models here; see `parity.d/59911.md`.

use std::collections::HashSet;
use std::sync::{Arc, LazyLock, Mutex};

use regex::{Regex, RegexBuilder};

use crate::types::{AssistantMessage, ContentBlock, Context, Message};

pub const THINKING_BINDING_RECOVERY_DIAGNOSTIC: &str = "anthropic_thinking_binding_recovery";

// DIVERGENCE(senpi#5587 matcher): upstream recognises only "Invalid `signature` in `thinking`
// block. The block is bound to a different conversation", and its unsigned-thinking fallback only
// the older unquoted "Invalid signature in thinking block". The live Anthropic 400 that bricked
// sessions on 2026-12-12 read "messages.1.content.0: Invalid `signature` in `thinking` block" with
// neither the suffix nor the unquoted form, so both recoveries match the wording with or without
// backticks and with or without the binding suffix.
static INVALID_THINKING_SIGNATURE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"Invalid `?signature`? in `?thinking`? block")
        .case_insensitive(true)
        .build()
        .unwrap_or_else(|error| panic!("thinking signature pattern: {error}"))
});

/// The provider refused a replayed thinking block's signature (bound elsewhere, or empty).
pub fn is_invalid_thinking_signature_text(text: &str) -> bool {
    INVALID_THINKING_SIGNATURE.is_match(text)
}

/// `${sessionKey}\0${turnKey}` of assistant turns whose signed thinking was removed after this 400.
pub(crate) static REJECTED_THINKING_TURNS: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

fn is_signed_thinking(block: &ContentBlock) -> bool {
    matches!(
        block,
        ContentBlock::Thinking(thinking)
            if thinking.thinking_signature.as_deref().is_some_and(|signature| !signature.is_empty())
    )
}

fn signed_thinking_count(message: &AssistantMessage) -> usize {
    message
        .content
        .iter()
        .filter(|block| is_signed_thinking(block))
        .count()
}

fn turn_key(message: &AssistantMessage) -> String {
    message
        .response_id
        .clone()
        .unwrap_or_else(|| format!("{}@{}", message.model, message.timestamp))
}

/// One request's view of the rejected turns: its own plus those remembered for its session.
pub struct ThinkingBindingRecovery {
    session_key: Option<String>,
    local_turns: Mutex<HashSet<String>>,
    removed_blocks: Mutex<usize>,
}

impl ThinkingBindingRecovery {
    pub fn new(session_key: Option<&str>) -> Self {
        Self {
            session_key: session_key.map(str::to_owned),
            local_turns: Mutex::new(HashSet::new()),
            removed_blocks: Mutex::new(0),
        }
    }

    fn session_turn(&self, key: &str) -> Option<String> {
        self.session_key
            .as_ref()
            .map(|session_key| format!("{session_key}\u{0}{key}"))
    }

    fn is_rejected(&self, message: &AssistantMessage) -> bool {
        let key = turn_key(message);
        if self
            .local_turns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(&key)
        {
            return true;
        }
        self.session_turn(&key).is_some_and(|turn| {
            REJECTED_THINKING_TURNS
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .contains(&turn)
        })
    }

    /// Marks every not-yet-rejected turn that replays signed thinking; returns the blocks it covers.
    /// Zero means the rebuilt request would be identical, so the refusal is final.
    pub fn reject_replayed_thinking(&self, messages: &[Message]) -> usize {
        let mut blocks = 0;
        for message in messages {
            let Message::Assistant(assistant) = message else {
                continue;
            };
            let count = signed_thinking_count(assistant);
            if count == 0 || self.is_rejected(assistant) {
                continue;
            }
            blocks += count;
            let key = turn_key(assistant);
            if let Some(turn) = self.session_turn(&key) {
                REJECTED_THINKING_TURNS
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(turn);
            }
            self.local_turns
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(key);
        }
        *self
            .removed_blocks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) += blocks;
        blocks
    }

    /// Signed thinking blocks this request removed after a refusal (for the recovery diagnostic).
    pub fn removed_blocks(&self) -> usize {
        *self
            .removed_blocks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The context without the signed thinking of rejected turns; `None` when nothing is removed.
    pub fn strip(&self, context: &Context) -> Option<Context> {
        let mut removed = false;
        let messages = context
            .messages
            .iter()
            .map(|message| {
                let Message::Assistant(assistant) = message else {
                    return message.clone();
                };
                if signed_thinking_count(assistant) == 0 || !self.is_rejected(assistant) {
                    return message.clone();
                }
                removed = true;
                let mut next = (**assistant).clone();
                next.content.retain(|block| !is_signed_thinking(block));
                Message::Assistant(Arc::new(next))
            })
            .collect();
        removed.then(|| Context {
            messages,
            ..context.clone()
        })
    }
}

pub fn thinking_binding_unrecoverable_message(cause: &str) -> String {
    format!(
        "Anthropic rejected this session's earlier reasoning as bound to a different conversation, and the request rebuilt without it was rejected too. Start a new session to continue. ({cause})"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::faux::{FauxAssistantMessageOptions, faux_assistant_message, faux_text};
    use crate::types::ThinkingContent;

    fn signed(signature: &str) -> ContentBlock {
        ContentBlock::Thinking(ThinkingContent {
            thinking_signature: Some(signature.to_owned()),
            ..ThinkingContent::default()
        })
    }

    #[test]
    fn matches_the_signature_refusal_with_or_without_backticks_and_binding_suffix() {
        for text in [
            r#"400 {"type":"error","error":{"type":"invalid_request_error","message":"messages.1.content.0: Invalid `signature` in `thinking` block"}}"#,
            "messages.1.content.0: Invalid `signature` in `thinking` block. The block is bound to a different conversation.",
            "Invalid signature in thinking block",
        ] {
            assert!(is_invalid_thinking_signature_text(text), "{text}");
        }
        assert!(!is_invalid_thinking_signature_text(
            "messages.0.content.0: Invalid `encrypted_content` in `search_result` block"
        ));
    }

    #[test]
    fn strips_only_signed_thinking_of_rejected_turns_and_remembers_them_per_session() {
        let mut assistant = faux_assistant_message(
            vec![signed("sig"), faux_text("answer")],
            FauxAssistantMessageOptions::default(),
        );
        assistant.response_id = Some("binding-unit-turn".into());
        let context = Context {
            messages: vec![Message::Assistant(Arc::new(assistant))],
            ..Context::default()
        };
        let recovery = ThinkingBindingRecovery::new(Some("binding-unit\u{0}base\u{0}model"));
        assert!(recovery.strip(&context).is_none());
        assert_eq!(recovery.reject_replayed_thinking(&context.messages), 1);
        assert_eq!(recovery.reject_replayed_thinking(&context.messages), 0);
        let stripped = recovery.strip(&context).expect("rejected turn is stripped");
        let Message::Assistant(stripped) = &stripped.messages[0] else {
            panic!("assistant message kept");
        };
        assert_eq!(stripped.content, vec![faux_text("answer")]);
        let later = ThinkingBindingRecovery::new(Some("binding-unit\u{0}base\u{0}model"));
        assert!(later.strip(&context).is_some());
        assert_eq!(later.reject_replayed_thinking(&context.messages), 0);
        assert!(ThinkingBindingRecovery::new(None).strip(&context).is_none());
    }
}
