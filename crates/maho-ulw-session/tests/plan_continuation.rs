//! Given/when/then tests for ulw-execute plan continuation (spec §4.7).

use maho_agent::types::AgentMessage;
use maho_ai::types::{AssistantMessage, Message};
use maho_ultrawork::turn_outcome::TurnPayload;
use maho_ulw_session::boulder::{BoulderRead, read_work};
use maho_ulw_session::checklist::parse_checklist;
use maho_ulw_session::plan_continuation::{
    PlanContinuation, PlanDecision, PlanSkip, has_continuable_work,
};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;

const PLAN: &str = ".omo/plans/release-prep.md";

fn clean_turn() -> TurnPayload {
    let message: AssistantMessage = serde_json::from_value(json!({
        "content": [{"type": "text", "text": "Row done."}],
        "api": "faux", "provider": "faux", "model": "faux",
        "usage": {"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,
            "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},
        "stopReason": "stop", "timestamp": 0
    }))
    .expect("assistant message");
    let messages: Vec<AgentMessage> = vec![Message::Assistant(Arc::new(message)).into()];
    TurnPayload::from_agent_end(&messages, Some(false), Some(false))
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    std::fs::write(path, text).expect("write");
}

fn boulder(cwd: &Path, status: &str, sessions: Value, worktree: Option<&str>) {
    write(
        &cwd.join(".omo/boulder.json"),
        &json!({"schema_version": 2, "active_work_id": "rel-2", "works": {"rel-2": {
            "work_id": "rel-2", "active_plan": PLAN, "plan_name": "release-prep",
            "session_ids": sessions, "status": status, "worktree_path": worktree,
            "started_at": "2026-12-01T00:00:00.000Z", "updated_at": "2026-12-01T01:00:00.000Z"}}})
        .to_string(),
    );
}

const THREE_ROWS: &str = "# Release prep\n\n## TODOs\n\n- [x] 1. bump the version\n- [ ] 2. write the changelog\n- [ ] 3. tag the release\n\n## Final Verification Wave\n\n";

/// Settles a clean turn that called a tool (or not), with background work live (or not).
fn settle_as(
    state: &PlanContinuation,
    cwd: &Path,
    used_tools: bool,
    background_live: bool,
) -> PlanDecision {
    state.record_turn("S", clean_turn(), used_tools);
    state.on_settled(cwd, "S", background_live)
}

/// Settles a clean turn that did work with nothing running in the background.
fn settle(state: &PlanContinuation, cwd: &Path) -> PlanDecision {
    settle_as(state, cwd, true, false)
}

/// The run ids `state` offers for session `S`, answering each offer with `recorded`.
fn offered(state: &PlanContinuation, cwd: &Path, recorded: bool) -> Vec<String> {
    let mut ids = Vec::new();
    state.observe_completion(cwd, "S", |run_id| {
        ids.push(run_id.to_owned());
        recorded
    });
    ids
}

#[test]
fn open_rows_start_one_hidden_continuation_naming_progress_and_next_row() {
    // Given work rel-2 active for senpi:S and a plan with one of three rows checked, when a clean
    // turn settles, then a continuation names "2 of 3" and the first open row.
    let dir = tempfile::tempdir().expect("dir");
    boulder(dir.path(), "active", json!(["senpi:S"]), None);
    write(&dir.path().join(PLAN), THREE_ROWS);
    let PlanDecision::Continue(text) = settle(&PlanContinuation::default(), dir.path()) else {
        panic!("continuation expected");
    };
    assert!(text.starts_with("<omo-senpi-ulw-execute-continuation>"));
    assert!(text.contains("2 of 3"));
    assert!(text.contains("2. write the changelog"));
    assert!(text.contains("senpi:S"));
    assert!(text.contains(".omo/ulw-execute/ledger.jsonl"));
}

#[test]
fn unchanged_state_retries_twice_then_waits_for_progress() {
    let dir = tempfile::tempdir().expect("dir");
    boulder(dir.path(), "active", json!(["senpi:S"]), None);
    write(&dir.path().join(PLAN), THREE_ROWS);
    let state = PlanContinuation::default();
    for _ in 0..3 {
        assert!(matches!(
            settle(&state, dir.path()),
            PlanDecision::Continue(_)
        ));
    }
    assert_eq!(
        settle(&state, dir.path()),
        PlanDecision::Skip(PlanSkip::RetryBudgetSpent)
    );
    write(
        &dir.path().join(PLAN),
        &THREE_ROWS.replace("- [ ] 2.", "- [x] 2."),
    );
    assert!(matches!(
        settle(&state, dir.path()),
        PlanDecision::Continue(_)
    ));
}

#[test]
fn an_unchanged_plan_is_not_retried_after_a_turn_that_called_no_tool() {
    // Given a continuation already sent for this plan state.
    let dir = tempfile::tempdir().expect("dir");
    boulder(dir.path(), "active", json!(["senpi:S"]), None);
    write(&dir.path().join(PLAN), THREE_ROWS);
    let state = PlanContinuation::default();
    assert!(matches!(
        settle(&state, dir.path()),
        PlanDecision::Continue(_)
    ));
    // When the turn it started called no tool, then the same prompt is not sent again.
    assert_eq!(
        settle_as(&state, dir.path(), false, false),
        PlanDecision::Skip(PlanSkip::UnchangedAfterIdleTurn)
    );
    // And the skipped settle spent none of the retry budget.
    for _ in 0..2 {
        assert!(matches!(
            settle(&state, dir.path()),
            PlanDecision::Continue(_)
        ));
    }
    assert_eq!(
        settle(&state, dir.path()),
        PlanDecision::Skip(PlanSkip::RetryBudgetSpent)
    );
}

#[test]
fn an_unchanged_plan_is_not_retried_while_background_work_is_live() {
    // Given a continuation already sent for this plan state.
    let dir = tempfile::tempdir().expect("dir");
    boulder(dir.path(), "active", json!(["senpi:S"]), None);
    write(&dir.path().join(PLAN), THREE_ROWS);
    let state = PlanContinuation::default();
    assert!(matches!(
        settle(&state, dir.path()),
        PlanDecision::Continue(_)
    ));
    // When the turn it started ended with a child task or monitor still running, then the same
    // prompt is not sent again: that work's result wakes the session.
    assert_eq!(
        settle_as(&state, dir.path(), true, true),
        PlanDecision::Skip(PlanSkip::UnchangedWhileWaiting)
    );
    // And once the work drained, a turn that did something may be retried.
    assert!(matches!(
        settle_as(&state, dir.path(), true, false),
        PlanDecision::Continue(_)
    ));
}

#[test]
fn a_changed_plan_continues_even_after_an_idle_turn_with_background_work_live() {
    // Given a continuation already sent for this plan state.
    let dir = tempfile::tempdir().expect("dir");
    boulder(dir.path(), "active", json!(["senpi:S"]), None);
    write(&dir.path().join(PLAN), THREE_ROWS);
    let state = PlanContinuation::default();
    assert!(matches!(
        settle(&state, dir.path()),
        PlanDecision::Continue(_)
    ));
    // When a row got checked, then the new state is continued whatever the last turn did.
    write(
        &dir.path().join(PLAN),
        &THREE_ROWS.replace("- [ ] 2.", "- [x] 2."),
    );
    assert!(matches!(
        settle_as(&state, dir.path(), false, true),
        PlanDecision::Continue(_)
    ));
}

#[test]
fn bare_session_ids_never_match() {
    let dir = tempfile::tempdir().expect("dir");
    boulder(dir.path(), "active", json!(["S"]), None);
    write(&dir.path().join(PLAN), THREE_ROWS);
    assert!(!has_continuable_work(dir.path(), "S"));
}

#[test]
fn finished_works_stop_and_paused_works_continue() {
    for (status, continuable) in [("completed", false), ("abandoned", false), ("paused", true)] {
        let dir = tempfile::tempdir().expect("dir");
        boulder(dir.path(), status, json!(["senpi:S"]), None);
        write(&dir.path().join(PLAN), THREE_ROWS);
        assert_eq!(
            has_continuable_work(dir.path(), "S"),
            continuable,
            "{status}"
        );
    }
}

#[test]
fn fenced_checkboxes_do_not_count() {
    let checklist = parse_checklist("## TODOs\n\n```md\n- [ ] 1. inside a fence\n```\n");
    assert_eq!(checklist.total, 0);
}

#[test]
fn plans_without_sections_fall_back_to_simple_rows() {
    let checklist = parse_checklist("# Notes\n\n* [ ] do x\n- [x] did y\n  - [ ] nested\n");
    assert_eq!(checklist.total, 2);
    assert_eq!(checklist.completed, 1);
    assert_eq!(checklist.next.as_deref(), Some("do x"));
}

#[test]
fn worktree_copy_of_the_plan_wins() {
    let dir = tempfile::tempdir().expect("dir");
    let worktree = dir.path().join("wt");
    boulder(
        dir.path(),
        "active",
        json!(["senpi:S"]),
        Some(worktree.to_str().expect("utf8")),
    );
    write(&dir.path().join(PLAN), THREE_ROWS);
    write(
        &worktree.join(PLAN),
        &THREE_ROWS.replace("- [ ] 2.", "- [x] 2."),
    );
    let PlanDecision::Continue(text) = settle(&PlanContinuation::default(), dir.path()) else {
        panic!("continuation expected");
    };
    assert!(text.contains("1 of 3"));
    assert!(text.contains("3. tag the release"));
}

#[test]
fn broken_state_file_is_silent() {
    let dir = tempfile::tempdir().expect("dir");
    write(&dir.path().join(".omo/boulder.json"), "{broken");
    assert_eq!(read_work(dir.path(), "S"), BoulderRead::NoState);
    assert_eq!(
        settle(&PlanContinuation::default(), dir.path()),
        PlanDecision::Skip(PlanSkip::NothingContinuable)
    );
}

#[test]
fn completion_is_reported_once_after_the_work_was_seen_open() {
    let dir = tempfile::tempdir().expect("dir");
    write(&dir.path().join(PLAN), THREE_ROWS);
    let state = PlanContinuation::default();
    boulder(dir.path(), "active", json!(["senpi:S"]), None);
    assert!(offered(&state, dir.path(), true).is_empty());
    boulder(dir.path(), "completed", json!(["senpi:S"]), None);
    assert_eq!(offered(&state, dir.path(), true), ["ulw-execute:rel-2"]);
    assert!(offered(&state, dir.path(), true).is_empty());

    let inherited = PlanContinuation::default();
    assert!(offered(&inherited, dir.path(), true).is_empty());
}

#[test]
fn a_completion_the_lifecycle_did_not_record_is_offered_again() {
    // Given work seen open and then completed, and a lifecycle that is not bound yet.
    let dir = tempfile::tempdir().expect("dir");
    write(&dir.path().join(PLAN), THREE_ROWS);
    let state = PlanContinuation::default();
    boulder(dir.path(), "active", json!(["senpi:S"]), None);
    assert!(offered(&state, dir.path(), true).is_empty());
    boulder(dir.path(), "completed", json!(["senpi:S"]), None);
    assert_eq!(offered(&state, dir.path(), false), ["ulw-execute:rel-2"]);
    // When the next call finds the lifecycle bound, then the completion is reported, and once.
    assert_eq!(offered(&state, dir.path(), true), ["ulw-execute:rel-2"]);
    assert!(offered(&state, dir.path(), true).is_empty());
}

#[test]
fn start_work_alias_disables_the_hook_without_unknown_option() {
    use maho_ext_api::*;
    let dir = tempfile::tempdir().expect("dir");
    let mut api = ExtensionApi::new(
        LoadedExtension::new(
            "<builtin:ulw-execute-continuation>",
            dir.path().into(),
            SourceInfo::default(),
        ),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    api.runtime.set_flag(
        "omo-senpi-start-work-continuation-disabled",
        FlagValue::Boolean(true),
    );
    maho_ulw_session::PlanContinuationExtension::default().register(&mut api);
    assert!(api.registered.handlers.is_empty());
}
