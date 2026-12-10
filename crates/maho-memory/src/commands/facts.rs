//! `/facts [retry [--conversation <id>]]` (`docs/cleanroom/specs/memory-surface.md` §3.10): the
//! facts lane's state for the identity, and a way to clear failures that stopped it.
use super::{CommandHost, CommandScope, Reply, denied, parse_args};
use crate::engine_session::last_facts_run;
use crate::facts_lane::{read_consumed, read_failures, write_failures};
use crate::failure_backoff::{FailureFilter, FailureState, clear_for_retry};

pub const GRAMMAR: &str = "/facts [retry [--conversation <id>]]";

fn overview(scope: &CommandScope) -> Reply {
    let store = &scope.store;
    let mut lines = vec![
        format!("Facts for {}", store.identity),
        format!(
            "Facts lane: {}",
            if scope.config.flag("/facts/enabled", true) {
                "on"
            } else {
                "off (memory.facts.enabled)"
            }
        ),
        format!("Last facts run: {}", last_facts_run(store)),
    ];
    let consumed = read_consumed(store);
    if consumed.consumed.is_empty() {
        lines.push("Watermarks: none yet".to_owned());
    } else {
        lines.push(format!(
            "Watermarks: {} conversations{}",
            consumed.consumed.len(),
            if consumed.consumed.contains_key(&scope.session) {
                ", including this one"
            } else {
                ", not this one yet"
            }
        ));
    }
    let failures = read_failures(store);
    if failures.is_empty() {
        lines.push("Failures: none".to_owned());
        return Reply::info(lines.join("\n"));
    }
    lines.push(format!("Failures: {}", failures.len()));
    for record in &failures {
        let state = match record.state {
            FailureState::Parked => "parked".to_owned(),
            FailureState::Backoff => format!(
                "retrying after {}",
                record.next_eligible_at.as_deref().unwrap_or("now")
            ),
        };
        lines.push(format!(
            "  {}: {} after {} attempts, {state}{}",
            record.conversation_id,
            record.last_reason.as_str(),
            record.streak,
            record
                .last_detail
                .as_deref()
                .map(|detail| format!(" ({detail})"))
                .unwrap_or_default()
        ));
    }
    let parked = failures
        .iter()
        .any(|record| record.state == FailureState::Parked);
    if parked {
        lines.push("Run /facts retry to clear them and extract again.".to_owned());
        return Reply::warning(lines.join("\n"));
    }
    Reply::info(lines.join("\n"))
}

/// `/facts` (§3.10). `start_current` starts one extraction for the current session now and says
/// whether it started.
pub fn facts(
    scope: &CommandScope,
    host: &dyn CommandHost,
    raw: &str,
    start_current: &dyn Fn() -> bool,
) -> Reply {
    let args = match parse_args(raw, &[], &["conversation"]) {
        Ok(args) => args,
        Err(error) => return Reply::usage(GRAMMAR, &error),
    };
    match args.positionals.as_slice() {
        [] if !args.has("conversation") => overview(scope),
        [sub] if sub == "retry" => {
            if host.write_denied() {
                return denied("/facts retry");
            }
            retry(scope, args.value("conversation"), start_current)
        }
        _ => Reply::usage(GRAMMAR, "Unknown arguments."),
    }
}

fn retry(
    scope: &CommandScope,
    conversation: Option<&str>,
    start_current: &dyn Fn() -> bool,
) -> Reply {
    let store = &scope.store;
    let before = read_failures(store);
    let filter = FailureFilter {
        conversation_id: conversation.map(str::to_owned),
        end_message_id: None,
    };
    let kept = clear_for_retry(&before, &filter);
    let mut cleared: Vec<String> = before
        .iter()
        .filter(|record| !kept.contains(record))
        .map(|record| record.conversation_id.clone())
        .collect();
    cleared.dedup();
    if cleared.is_empty() {
        return Reply::info(match conversation {
            Some(id) => format!("No facts failures recorded for conversation {id}."),
            None => "No facts failures to clear.".to_owned(),
        });
    }
    if let Err(error) = write_failures(store, &kept) {
        return Reply::error(format!("Could not clear the failures: {error}"));
    }
    let mut text = format!(
        "Cleared facts failures for {} conversation(s): {}.",
        cleared.len(),
        cleared.join(", ")
    );
    if cleared.contains(&scope.session) {
        if start_current() {
            text.push_str("\nExtracting this conversation now.");
        } else {
            text.push_str("\nThis conversation is extracted at its next settle.");
        }
    }
    if cleared.iter().any(|id| id != &scope.session) {
        text.push_str("\nOther conversations retry at their next settle.");
    }
    Reply::info(text)
}

#[cfg(test)]
mod tests {
    use super::super::testing::{FakeHost, scope};
    use super::*;
    use crate::failure_backoff::{FailureReason, FailureRecord};
    use serde_json::json;
    use std::cell::Cell;

    fn parked(conversation: &str) -> FailureRecord {
        FailureRecord {
            conversation_id: conversation.to_owned(),
            end_message_id: "range".to_owned(),
            end_snapshot_line: 0,
            state: FailureState::Parked,
            streak: 5,
            first_failure_at: "2026-12-01T00:00:00.000Z".to_owned(),
            last_failure_at: "2026-12-02T00:00:00.000Z".to_owned(),
            last_reason: FailureReason::InvalidExtraction,
            last_detail: Some("bad reply".to_owned()),
            last_failure_id: "f1".to_owned(),
            next_eligible_at: None,
            parked_at: Some("2026-12-02T00:00:00.000Z".to_owned()),
        }
    }

    #[test]
    fn a_parked_record_is_listed_and_retry_starts_one_extraction() {
        let dir = tempfile::tempdir().expect("dir");
        let scope = scope(dir.path(), json!({}));
        write_failures(&scope.store, &[parked("session-1")]).expect("write");
        let host = FakeHost::default();
        let starts = Cell::new(0usize);
        let start = || {
            starts.set(starts.get() + 1);
            true
        };
        let overview = facts(&scope, &host, "", &start);
        assert!(overview.text.contains("session-1"), "{}", overview.text);
        assert!(overview.text.contains("/facts retry"));
        assert_eq!(starts.get(), 0);
        let reply = facts(&scope, &host, "retry", &start);
        assert!(reply.text.contains("session-1"), "{}", reply.text);
        assert!(read_failures(&scope.store).is_empty());
        assert_eq!(starts.get(), 1);
    }

    #[test]
    fn retry_of_another_conversation_starts_nothing_here() {
        let dir = tempfile::tempdir().expect("dir");
        let scope = scope(dir.path(), json!({}));
        write_failures(&scope.store, &[parked("other"), parked("session-1")]).expect("write");
        let starts = Cell::new(0usize);
        let start = || {
            starts.set(starts.get() + 1);
            true
        };
        let reply = facts(
            &scope,
            &FakeHost::default(),
            "retry --conversation other",
            &start,
        );
        assert!(reply.text.contains("other"));
        assert_eq!(read_failures(&scope.store).len(), 1);
        assert_eq!(starts.get(), 0);
        let none = facts(
            &scope,
            &FakeHost::default(),
            "retry --conversation missing",
            &start,
        );
        assert!(none.text.starts_with("No facts failures"));
    }

    #[test]
    fn unknown_subcommand_is_a_usage_error() {
        let dir = tempfile::tempdir().expect("dir");
        let scope = scope(dir.path(), json!({}));
        let reply = facts(&scope, &FakeHost::default(), "bogus", &|| false);
        assert_eq!(reply.level, super::super::Level::Error);
    }
}
