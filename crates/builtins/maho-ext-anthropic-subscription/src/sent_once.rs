//! Port of `sent-once.ts`: this lane sends a text several messages carry once per request.
use maho_ai::types::Message;
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex, MutexGuard, PoisonError},
};

/// How many messages a session had while Claude Code owned compaction: its copy of them may be summarized.
static OWNED_BY_CLAUDE_CODE: LazyLock<Mutex<HashMap<String, usize>>> =
    LazyLock::new(Default::default);
fn owned() -> MutexGuard<'static, HashMap<String, usize>> {
    OWNED_BY_CLAUDE_CODE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// senpi compacted the session: Claude Code starts a new copy of the conversation from senpi's messages.
pub fn forget_claude_code_ownership(session: &str) {
    owned().remove(session);
}

/// The messages as this lane sends them, and as the restart binding hashes them. When Claude Code owns compaction it
/// summarizes its own copy of the conversation, so an earlier text may be gone there: every copy goes out whole. Once
/// the user hands compaction back, the messages from that time stay whole and do not count as shown.
pub fn send_once_per_request(
    messages: &mut [Message],
    session: Option<&str>,
    senpi_owns_compaction: bool,
) {
    let whole = match session {
        Some(session) if !senpi_owns_compaction => {
            // A side request of the session can carry fewer messages.
            let mut owned = owned();
            let whole = owned.entry(session.to_owned()).or_default();
            *whole = (*whole).max(messages.len());
            messages.len()
        }
        Some(session) => owned().get(session).copied().unwrap_or(0),
        None if !senpi_owns_compaction => messages.len(),
        None => 0,
    }
    .min(messages.len());
    let (kept, projected) = messages.split_at_mut(whole);
    for message in kept {
        if let Message::User(user) = message {
            user.details = None;
        }
    }
    maho_agent::harness::repeated_text::project_repeated_text(projected);
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_ai::types::{UserContent, UserMessage};

    fn repeated(count: usize) -> Vec<Message> {
        let text = "rule ".repeat(40);
        vec![
            Message::User(UserMessage {
                details: Some(
                    serde_json::json!({"repeatableText":[{"source":"rules","start":0,"length":text.len()}]})
                ),
                content: UserContent::Text(text),
                timestamp: 0,
            });
            count
        ]
    }
    fn whole(messages: &[Message]) -> Vec<bool> {
        messages
            .iter()
            .map(|message| {
                matches!(message, Message::User(UserMessage { content: UserContent::Text(text), details: None, .. }) if text.starts_with("rule"))
            })
            .collect()
    }

    #[test]
    fn messages_claude_code_may_have_summarized_stay_whole() {
        let session = "sent-once-ownership";
        let mut messages = repeated(2);
        send_once_per_request(&mut messages, Some(session), false);
        assert_eq!(whole(&messages), [true, true]);
        let mut messages = repeated(4);
        send_once_per_request(&mut messages, Some(session), true);
        assert_eq!(whole(&messages), [true, true, true, false]);
        forget_claude_code_ownership(session);
        let mut messages = repeated(2);
        send_once_per_request(&mut messages, Some(session), true);
        assert_eq!(whole(&messages), [true, false]);
    }
}
