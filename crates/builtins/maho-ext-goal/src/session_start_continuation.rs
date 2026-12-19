//! Port of senpi goal/session-start-continuation.ts.
//!
//! ADAPTATION(goal/session-start-continuation.ts): upstream's `queueGoalContinuation` is the delivery owner's
//! `queue_waiting_out_limit` (`delivery.rs`), which already routes the session-start wake through the shared verdict
//! and delivery accounting; this module keeps the two branch readers.
use maho_agent::types::AgentMessage;
use maho_ai::types::{AssistantMessage, Message, StopReason};
use maho_ext_api::SessionEntry;
use std::sync::Arc;

const GOAL_CONTINUATION_MESSAGE_TYPE: &str = "goal-continuation";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TrailingGoalContinuations {
    /// Continuations whose turn ran: the unattended loop the load-time flood guard bounds.
    pub counted: usize,
    /// The newest continuation was refused for a usage or rate limit, so the goal was waiting that limit out.
    pub waiting_out_limit: bool,
}

fn message_role(entry: &SessionEntry) -> Option<&str> {
    if entry.kind != "message" {
        return None;
    }
    entry
        .data
        .get("message")
        .and_then(|message| message.get("role"))
        .and_then(serde_json::Value::as_str)
}

fn is_goal_continuation(entry: &SessionEntry) -> bool {
    entry.kind == "custom_message"
        && entry
            .data
            .get("customType")
            .and_then(serde_json::Value::as_str)
            == Some(GOAL_CONTINUATION_MESSAGE_TYPE)
}

/// The assistant answer an entry holds; `None` when it does not parse, which no reader treats as a provider error.
fn assistant_of(entry: &SessionEntry) -> Option<Arc<AssistantMessage>> {
    serde_json::from_value(entry.data.get("message")?.clone())
        .ok()
        .map(Arc::new)
}

fn ended_on_error(message: Option<&Arc<AssistantMessage>>) -> bool {
    message.is_some_and(|message| message.stop_reason == StopReason::Error)
}

fn is_limit_refused(message: &Arc<AssistantMessage>) -> bool {
    crate::provider_retry::is_limit_refusal(&[AgentMessage::Llm(Message::Assistant(
        message.clone(),
    ))])
}

/// Reads the goal continuations queued since the most recent real user message in the branch (mirrors the
/// todo-gate / todo-bridge backward branch read). A real user message is the only reset: the assistant turns in
/// between are exactly the unattended loop the load-time admission guard exists to stop.
///
/// A continuation the provider refused for a usage or rate limit ran no model turn, so it is not part of that
/// loop (senpi#4085). A goal that waited a limit out for more wakes than the cap is therefore not a flood, and it
/// resumes after a restart or a config reload.
pub fn read_trailing_goal_continuations(entries: &[SessionEntry]) -> TrailingGoalContinuations {
    let mut counted = 0;
    let mut waiting_out_limit = None;
    let mut turn: Vec<Option<Arc<AssistantMessage>>> = Vec::new();
    for entry in entries.iter().rev() {
        if entry.kind == "message" {
            match message_role(entry) {
                Some("user") => break,
                Some("assistant") => turn.push(assistant_of(entry)),
                _ => {}
            }
            continue;
        }
        if !is_goal_continuation(entry) {
            continue;
        }
        let refused = was_refused_for_limit(&turn);
        waiting_out_limit.get_or_insert(refused);
        if !refused {
            counted += 1;
        }
        turn.clear();
    }
    TrailingGoalContinuations {
        counted,
        waiting_out_limit: waiting_out_limit.unwrap_or(false),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TrailingProviderFailure {
    /// The newest answer in the branch, which ended on a provider error.
    pub failure: Arc<AssistantMessage>,
    /// Runs in a row that ended on a provider error, newest included: the retry attempt the backoff had reached.
    pub attempts: u32,
}

/// Reads whether the branch's newest run ended on a provider error (senpi#7449), and how many runs before it did too,
/// back to the last real user message or the last run that ended otherwise. A run is bounded by goal continuations.
pub fn read_trailing_provider_failure(entries: &[SessionEntry]) -> Option<TrailingProviderFailure> {
    let mut failure = None;
    let mut attempts = 0_u32;
    let mut newest_of_run: Option<Option<Arc<AssistantMessage>>> = None;
    // The start of the branch bounds the oldest run like a user message (`index >= -1`).
    for entry in entries.iter().rev().map(Some).chain([None]) {
        if let Some(entry) = entry
            && message_role(entry) == Some("assistant")
        {
            newest_of_run.get_or_insert_with(|| assistant_of(entry));
            continue;
        }
        let user_message = entry.is_some_and(|entry| message_role(entry) == Some("user"));
        let continuation = entry.is_some_and(is_goal_continuation);
        if entry.is_some() && !user_message && !continuation {
            continue;
        }
        let newest = newest_of_run.take().flatten();
        if !ended_on_error(newest.as_ref()) {
            break;
        }
        if failure.is_none() {
            failure = newest;
        }
        attempts += 1;
        if !continuation {
            break;
        }
    }
    failure.map(|failure| TrailingProviderFailure { failure, attempts })
}

fn was_refused_for_limit(turn: &[Option<Arc<AssistantMessage>>]) -> bool {
    // The branch is scanned backwards, so turn[0] is the newest answer: the error that ended the fallback ladder.
    turn.first()
        .is_some_and(|newest| newest.as_ref().is_some_and(is_limit_refused))
        && turn.iter().all(|message| ended_on_error(message.as_ref()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_ai::types::{
        ProviderDiagnostic, ProviderDiagnosticCategory, ProviderDiagnosticEvidence,
    };

    fn entry(kind: &str, data: serde_json::Value) -> SessionEntry {
        SessionEntry {
            id: String::new(),
            parent_id: None,
            timestamp: String::new(),
            kind: kind.into(),
            data,
        }
    }
    fn continuation() -> SessionEntry {
        entry(
            "custom_message",
            serde_json::json!({"customType":"goal-continuation"}),
        )
    }
    fn user() -> SessionEntry {
        entry("message", serde_json::json!({"message":{"role":"user"}}))
    }
    fn answer(
        stop_reason: StopReason,
        category: Option<ProviderDiagnosticCategory>,
    ) -> SessionEntry {
        let mut assistant =
            maho_ai::providers::faux::faux_assistant_message("", Default::default());
        assistant.stop_reason = stop_reason;
        assistant.timestamp = 7;
        assistant.provider_diagnostic = category.map(|category| ProviderDiagnostic {
            category,
            http_status: Some(429),
            code: None,
            evidence: ProviderDiagnosticEvidence::StructuredStatus,
            resets_at: None,
        });
        entry(
            "message",
            serde_json::json!({"message": serde_json::to_value(&assistant).unwrap()}),
        )
    }
    fn refused() -> SessionEntry {
        answer(
            StopReason::Error,
            Some(ProviderDiagnosticCategory::RateLimit),
        )
    }
    fn outage() -> SessionEntry {
        answer(
            StopReason::Error,
            Some(ProviderDiagnosticCategory::ProviderUnavailable),
        )
    }
    fn clean() -> SessionEntry {
        answer(StopReason::Stop, None)
    }

    #[test]
    fn history_counter_resets_only_at_real_user_message() {
        let mut entries = vec![
            continuation(),
            user(),
            continuation(),
            entry(
                "message",
                serde_json::json!({"message":{"role":"assistant"}}),
            ),
            entry("custom_message", serde_json::json!({"customType":"notice"})),
            continuation(),
        ];
        assert_eq!(read_trailing_goal_continuations(&entries).counted, 2);
        entries.push(user());
        assert_eq!(
            read_trailing_goal_continuations(&entries),
            TrailingGoalContinuations::default()
        );
        assert_eq!(
            read_trailing_goal_continuations(&[]),
            TrailingGoalContinuations::default()
        );
    }

    // senpi#4085: a continuation the provider refused for a limit ran no turn, so it is not counted toward the flood
    // guard, and the newest one being refused means the goal was waiting that limit out.
    #[test]
    fn a_limit_refused_continuation_is_not_counted_and_marks_the_limit_wait() {
        let mut entries = vec![user(), continuation(), clean()];
        for _ in 0..20 {
            entries.extend([continuation(), refused()]);
        }
        assert_eq!(
            read_trailing_goal_continuations(&entries),
            TrailingGoalContinuations {
                counted: 1,
                waiting_out_limit: true,
            }
        );
        // An outage refusal is still part of the loop, and the newest continuation decides the limit wait.
        entries.extend([continuation(), outage()]);
        assert_eq!(
            read_trailing_goal_continuations(&entries),
            TrailingGoalContinuations {
                counted: 2,
                waiting_out_limit: false,
            }
        );
        // A turn that also answered cleanly ran, whatever else it hit.
        let mixed = vec![continuation(), clean(), refused()];
        assert_eq!(
            read_trailing_goal_continuations(&mixed),
            TrailingGoalContinuations {
                counted: 1,
                waiting_out_limit: false,
            }
        );
        // Only the answer that ended the fallback ladder decides: a limit refusal before an outage on the same
        // turn is not a limit wait (senpi 83b8fc2bb9).
        let ladder = vec![continuation(), refused(), outage()];
        assert_eq!(
            read_trailing_goal_continuations(&ladder),
            TrailingGoalContinuations {
                counted: 1,
                waiting_out_limit: false,
            }
        );
    }

    // senpi#7449: the newest run ended on a provider error; every run before it that did too, back to the user
    // message, counts toward the retry attempt.
    #[test]
    fn the_trailing_provider_failure_counts_failed_runs_back_to_the_user_message() {
        let entries = vec![
            user(),
            clean(),
            continuation(),
            outage(),
            continuation(),
            refused(),
        ];
        let failure = read_trailing_provider_failure(&entries).unwrap();
        assert_eq!(failure.attempts, 2);
        assert_eq!(
            failure
                .failure
                .provider_diagnostic
                .as_ref()
                .unwrap()
                .category,
            ProviderDiagnosticCategory::RateLimit
        );
        // The first run's failure counts too when it reaches the start of the branch.
        let from_start = vec![refused(), continuation(), refused()];
        assert_eq!(
            read_trailing_provider_failure(&from_start)
                .unwrap()
                .attempts,
            2
        );
        // A newest run that ended cleanly, or a branch with no answer yet, is no provider failure.
        assert_eq!(
            read_trailing_provider_failure(&[user(), refused(), continuation(), clean()]),
            None
        );
        assert_eq!(
            read_trailing_provider_failure(&[user(), continuation()]),
            None
        );
        assert_eq!(read_trailing_provider_failure(&[]), None);
    }
}
