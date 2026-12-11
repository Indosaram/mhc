//! Given/when/then tests for the ulw-loop session hook (spec §3.6) and the plan reader.

use maho_agent::types::AgentMessage;
use maho_ai::types::{AssistantMessage, Message};
use maho_ext_api::*;
use maho_ulw_session::UlwLoopExtension;
use maho_ulw_session::footer::{FRAMES, FooterAnimator, STATUS_KEY};
use maho_ulw_session::plan_state::{
    PlanRead, is_active, normalize_session_id, read_plan, session_dir,
};
use maho_ulw_session::session::{
    CONTINUATION_CAP, EndDecision, LEGACY_DISABLE_FLAG, LoopEngine, LoopSkip, RunCompletion,
    RunState, SettleDecision,
};
use maho_ulw_session::steer_directive::{SteerApplier, find_directives};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::{Arc, Mutex};

fn assistant(stop: &str) -> AssistantMessage {
    serde_json::from_value(json!({
        "content": [{"type": "text", "text": "Progress made."}],
        "api": "faux", "provider": "faux", "model": "faux",
        "usage": {"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,
            "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},
        "stopReason": stop, "timestamp": 0
    }))
    .expect("assistant message")
}

fn turn(stop: &str, aborted: bool, will_retry: bool) -> maho_ultrawork::turn_outcome::TurnPayload {
    let messages: Vec<AgentMessage> = vec![Message::Assistant(Arc::new(assistant(stop))).into()];
    maho_ultrawork::turn_outcome::TurnPayload::from_agent_end(
        &messages,
        Some(aborted),
        Some(will_retry),
    )
}

fn clean() -> maho_ultrawork::turn_outcome::TurnPayload {
    turn("stop", false, false)
}

fn active_run(snapshot: &str) -> RunState {
    RunState {
        active: true,
        snapshot: Some(snapshot.into()),
    }
}

fn plan(created: &str, story_status: &str, criterion: &str, complete: bool) -> Value {
    let mut plan = json!({
        "version": 1, "revision": 1, "createdAt": created, "codexGoalMode": "aggregate",
        "goals": [{"id": "G001-speed-up", "title": "Speed up", "objective": "Speed up",
            "status": story_status, "attempt": 1,
            "successCriteria": [{"id": "C001", "scenario": "s", "userModel": "happy",
                "expectedEvidence": "e", "essential": true, "capturedEvidence": null,
                "status": criterion}]}]
    });
    if complete {
        plan["aggregateCompletion"] =
            json!({"status": "complete", "completedAt": created, "evidence": "ok"});
    }
    plan
}

fn write_plan(cwd: &Path, session: &str, plan: &Value) {
    let dir = session_dir(cwd, session).expect("scope");
    std::fs::create_dir_all(&dir).expect("mkdir");
    std::fs::write(dir.join("goals.json"), format!("{plan:#}\n")).expect("write plan");
}

fn settle(engine: &LoopEngine, run: RunState, fingerprint: Option<u64>) -> SettleDecision {
    assert_eq!(
        engine.on_agent_end("s", clean(), false, || run),
        EndDecision::Pending
    );
    engine.on_settled("s", fingerprint)
}

#[test]
fn session_ids_normalize_into_directory_names() {
    assert_eq!(normalize_session_id("a/b").as_deref(), Some("a-b"));
    assert_eq!(normalize_session_id("../x y").as_deref(), Some("x-y"));
    assert_eq!(normalize_session_id(".."), None);
    assert_eq!(
        normalize_session_id("team/a b").as_deref(),
        Some("team-a-b")
    );
}

#[test]
fn clean_turn_on_an_active_run_continues_once() {
    // Given an active plan and a clean finished turn, when the session settles, then exactly one
    // continuation is decided.
    let engine = LoopEngine::default();
    assert_eq!(
        settle(&engine, active_run("a"), None),
        SettleDecision::Continue
    );
    assert_eq!(
        engine.on_settled("s", None),
        SettleDecision::Skip(LoopSkip::NoPendingDecision)
    );
}

#[test]
fn three_idle_settles_stop_and_an_edit_resets_the_counter() {
    let engine = LoopEngine::default();
    assert_eq!(
        settle(&engine, active_run("same"), Some(1)),
        SettleDecision::Continue
    );
    assert_eq!(
        settle(&engine, active_run("same"), Some(1)),
        SettleDecision::Continue
    );
    assert_eq!(
        settle(&engine, active_run("same"), Some(1)),
        SettleDecision::Skip(LoopSkip::Idle)
    );

    let engine = LoopEngine::default();
    settle(&engine, active_run("same"), Some(1));
    settle(&engine, active_run("same"), Some(1));
    engine.note_edit("s");
    assert_eq!(
        settle(&engine, active_run("same"), Some(1)),
        SettleDecision::Continue
    );
}

#[test]
fn the_cap_stops_continuations_until_the_user_speaks() {
    let engine = LoopEngine::default();
    for round in 0..CONTINUATION_CAP {
        assert_eq!(
            settle(&engine, active_run(&format!("state {round}")), None),
            SettleDecision::Continue
        );
    }
    assert_eq!(
        engine.on_agent_end("s", clean(), false, || active_run("next")),
        EndDecision::SkipCap
    );
    engine.on_user_input("s");
    assert_eq!(
        engine.on_agent_end("s", clean(), false, || active_run("next")),
        EndDecision::Pending
    );
}

#[test]
fn aborted_retrying_or_errored_turns_never_continue() {
    for payload in [
        turn("stop", true, false),
        turn("stop", false, true),
        turn("error", false, false),
    ] {
        let engine = LoopEngine::default();
        engine.on_agent_end("s", payload, false, || active_run("a"));
        assert_eq!(
            engine.on_settled("s", None),
            SettleDecision::Skip(LoopSkip::TurnOutcome)
        );
    }
}

#[test]
fn a_completed_run_is_inactive_and_does_not_continue() {
    let dir = tempfile::tempdir().expect("dir");
    write_plan(
        dir.path(),
        "s",
        &plan("2026-12-01T00:00:00.000Z", "complete", "pass", true),
    );
    let read = read_plan(&session_dir(dir.path(), "s").expect("scope"));
    let run = RunState::from_read(&read);
    assert!(!run.active);
    let engine = LoopEngine::default();
    assert_eq!(
        settle(&engine, run, None),
        SettleDecision::Skip(LoopSkip::Inactive)
    );
}

#[test]
fn plan_continuation_work_takes_precedence() {
    let engine = LoopEngine::default();
    assert_eq!(
        engine.on_agent_end("s", clean(), true, || active_run("a")),
        EndDecision::SkipPlanPrecedence
    );
    assert_eq!(
        engine.on_settled("s", None),
        SettleDecision::Skip(LoopSkip::NoPendingDecision)
    );
}

fn recording_applier(calls: Arc<Mutex<Vec<Value>>>) -> SteerApplier {
    Arc::new(move |_cwd, _session, batch| {
        calls.lock().expect("calls").push(batch.clone());
        Ok(json!({"ok": true, "accepted": true}))
    })
}

#[test]
fn steer_while_streaming_gets_the_reminder_only_when_the_run_is_open() {
    let dir = tempfile::tempdir().expect("dir");
    let hook = UlwLoopExtension::default();
    let (text, _) = hook.transform_user_input(dir.path(), "s", "also handle the edge case", true);
    assert_eq!(text, None, "no run, no change");

    write_plan(
        dir.path(),
        "s",
        &plan("2026-12-01T00:00:00.000Z", "in_progress", "pending", false),
    );
    let (text, _) = hook.transform_user_input(dir.path(), "s", "also handle the edge case", true);
    let text = text.expect("transformed");
    assert!(text.starts_with("also handle the edge case\n\n"));
    assert!(text.trim_end().ends_with("</omo-senpi-ulw-loop>"));
    assert!(text.contains("<omo-senpi-ulw-loop>"));

    let (text, _) = hook.transform_user_input(dir.path(), "s", "plain prompt", false);
    assert_eq!(text, None, "not a steer");
}

#[test]
fn steer_directives_are_applied_through_the_cli_with_prompt_defaults() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let hook =
        UlwLoopExtension::default().with_steer_applier(recording_applier(Arc::clone(&calls)));
    let dir = tempfile::tempdir().expect("dir");
    let prompt = "please OMO_ULW_LOOP_STEER: {\"kind\":\"add_subgoal\",\"title\":\"Docs\",\"objective\":\"Write docs {draft}\",\"evidence\":\"asked\",\"rationale\":\"needed\"} thanks";
    let (text, warning) = hook.transform_user_input(dir.path(), "s", prompt, false);
    assert_eq!(warning, None);
    assert!(text.expect("note").contains("<omo-senpi-ulw-loop>"));
    let calls = calls.lock().expect("calls");
    assert_eq!(calls.len(), 1);
    let proposal = &calls[0][0];
    assert_eq!(proposal["kind"], "add_subgoal");
    assert_eq!(proposal["objective"], "Write docs {draft}");
    assert_eq!(proposal["source"], "user_prompt_submit");
    assert!(
        proposal["promptSignature"]
            .as_str()
            .expect("signature")
            .starts_with("prompt-")
    );
    assert!(find_directives("OMO_ULW_LOOP_STEER: not json").is_empty());
}

#[derive(Default)]
struct StatusUi(Mutex<Vec<(String, Option<String>)>>);

impl ExtensionUi for StatusUi {
    fn select<'a>(
        &'a self,
        _: &'a str,
        _: &'a [String],
        _: ExtensionUiDialogOptions,
    ) -> UiFuture<'a, Option<String>> {
        Box::pin(async { None })
    }
    fn confirm<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: ExtensionUiDialogOptions,
    ) -> UiFuture<'a, bool> {
        Box::pin(async { false })
    }
    fn input<'a>(
        &'a self,
        _: &'a str,
        _: Option<&'a str>,
        _: ExtensionUiDialogOptions,
    ) -> UiFuture<'a, Option<String>> {
        Box::pin(async { None })
    }
    fn notify(&self, _: &str, _: NotificationType) {}
    fn set_status(&self, key: &str, text: Option<&str>) {
        self.0
            .lock()
            .expect("statuses")
            .push((key.to_owned(), text.map(str::to_owned)));
    }
    fn set_widget(&self, _: &str, _: Option<WidgetContent>, _: ExtensionWidgetOptions) {}
    fn set_header(&self, _: Option<ComponentFactory>) {}
    fn set_footer(&self, _: Option<ComponentFactory>) {}
    fn set_title(&self, _: &str) {}
    fn paste_to_editor(&self, _: &str) {}
    fn set_editor_text(&self, _: &str) {}
    fn get_editor_text(&self) -> String {
        String::new()
    }
    fn custom(&self, _: ComponentFactory, _: CustomUiOptions) -> ExtensionFuture<'_, JsonValue> {
        Box::pin(async { Err("UI not available".into()) })
    }
    fn theme(&self) -> Theme {
        Theme::default()
    }
}

#[test]
fn footer_label_is_published_then_cleared_once() {
    let recorder = Arc::new(StatusUi::default());
    let ui: Arc<dyn ExtensionUi> = recorder.clone();
    let footer = FooterAnimator::default();
    footer.update(&ui, true);
    footer.update(&ui, true);
    footer.update(&ui, false);
    footer.update(&ui, false);
    let statuses = recorder.0.lock().expect("statuses").clone();
    assert_eq!(
        statuses,
        vec![
            (STATUS_KEY.to_owned(), Some(FRAMES[0].to_owned())),
            (STATUS_KEY.to_owned(), None),
        ]
    );
}

#[test]
fn run_completion_is_reported_once_and_never_for_an_inherited_run() {
    let created = "2026-12-02T08:00:00.000Z";
    let observer = RunCompletion::default();
    assert_eq!(
        observer.observe(&PlanRead::Plan(plan(
            created,
            "in_progress",
            "pending",
            false
        ))),
        None
    );
    let complete = PlanRead::Plan(plan(created, "complete", "pass", true));
    assert_eq!(
        observer.observe(&complete),
        Some(format!("ulw-loop:{created}"))
    );
    assert_eq!(observer.observe(&complete), None);

    let inherited = RunCompletion::default();
    assert_eq!(inherited.observe(&complete), None);
}

#[test]
fn reader_prefers_newer_records_and_keeps_hand_added_stories() {
    let dir = tempfile::tempdir().expect("dir");
    let scope = session_dir(dir.path(), "qa7").expect("scope");
    std::fs::create_dir_all(scope.join("revisions")).expect("mkdir");
    let mut recorded = plan("2026-12-01T00:00:00.000Z", "pending", "pending", false);
    recorded["revision"] = json!(2);
    std::fs::write(
        scope.join("revisions/00000002.json"),
        json!({"version": 1, "revision": 2, "plan": recorded, "ledger": []}).to_string(),
    )
    .expect("record");
    let mut cached = recorded.clone();
    cached["goals"].as_array_mut().expect("goals").push(
        json!({"id": "G002", "title": "t", "objective": "o", "status": "pending",
            "attempt": 0, "successCriteria": []}),
    );
    std::fs::write(scope.join("goals.json"), cached.to_string()).expect("cached");
    let PlanRead::Plan(chosen) = read_plan(&scope) else {
        panic!("plan expected");
    };
    assert_eq!(chosen["goals"].as_array().expect("goals").len(), 2);
    assert!(is_active(&chosen));

    std::fs::write(scope.join("goals.json"), "{\"version\": 2}").expect("bad");
    assert!(
        matches!(read_plan(&scope), PlanRead::Plan(_)),
        "record still wins"
    );
    let empty = tempfile::tempdir().expect("dir");
    assert_eq!(read_plan(empty.path()), PlanRead::Missing);
}

#[test]
fn legacy_disable_flag_registers_no_handlers() {
    let dir = tempfile::tempdir().expect("dir");
    let make_api = || {
        ExtensionApi::new(
            LoadedExtension::new(
                "<builtin:ulw-loop>",
                dir.path().into(),
                SourceInfo::default(),
            ),
            ExtensionSessionProfile::default(),
            EventBus::default(),
            ExtensionRuntime::default(),
        )
    };
    let mut disabled = make_api();
    disabled
        .runtime
        .set_flag(LEGACY_DISABLE_FLAG, FlagValue::Boolean(true));
    UlwLoopExtension::default().register(&mut disabled);
    assert!(disabled.registered.handlers.is_empty());

    let mut enabled = make_api();
    UlwLoopExtension::default().register(&mut enabled);
    assert!(
        enabled
            .registered
            .handlers
            .contains_key(&EventKind::AgentSettled)
    );
}
