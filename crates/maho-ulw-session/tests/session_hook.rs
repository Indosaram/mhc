//! Given/when/then tests for the ulw-loop session hook (spec §3.6) and the plan reader.

use maho_agent::types::AgentMessage;
use maho_ai::types::{AssistantMessage, Message};
use maho_ext_api::*;
use maho_ulw_loop::model::Plan;
use maho_ulw_session::UlwLoopExtension;
use maho_ulw_session::footer::{FRAMES, FooterAnimator, STATUS_KEY};
use maho_ulw_session::plan_continuation::DISABLE_FLAG as PLAN_DISABLE_FLAG;
use maho_ulw_session::plan_state::{
    PlanRead, is_active, normalize_session_id, read_plan, session_dir,
};
use maho_ulw_session::session::{
    CONTINUATION_CAP, EndDecision, LEGACY_DISABLE_FLAG, LoopEngine, LoopSkip, RunCompletion,
    RunState, SettleDecision, refreshes_run_state, yields_to_plan_continuation,
};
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

fn typed(plan: Value) -> Box<Plan> {
    Box::new(serde_json::from_value(plan).expect("a v1 plan"))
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
    let read = read_plan(dir.path(), "s");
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

/// Runs `mhc ulw-loop <args> --session-id s --json` in process and returns its JSON document.
fn ulw(cwd: &Path, args: &[&str]) -> Value {
    let mut full: Vec<&str> = args.to_vec();
    full.extend(["--session-id", "s", "--json"]);
    let outcome = maho_ulw_loop::run_with(&maho_ulw_loop::Invocation::new(cwd, &full));
    serde_json::from_str(&outcome.stdout).expect("one JSON document")
}

fn started_plan(cwd: &Path) {
    ulw(cwd, &["create-goals", "--brief", "- add retry"]);
    ulw(cwd, &["complete-goals"]);
}

fn story_titles(cwd: &Path) -> Vec<String> {
    ulw(cwd, &["status"])["plan"]["goals"]
        .as_array()
        .expect("goals")
        .iter()
        .map(|story| story["title"].as_str().expect("title").to_owned())
        .collect()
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
fn object_alias_and_array_directives_are_applied_in_process_with_the_prompt_source() {
    // Given a started plan with one story.
    let dir = tempfile::tempdir().expect("dir");
    started_plan(dir.path());
    let add = |title: &str| {
        json!({"kind": "add_subgoal", "title": title, "objective": format!("Do {title}"),
            "evidence": "the user asked", "rationale": "more scope", "source": "agent"})
    };
    let prompt = format!(
        "Please adjust.\nOMO_ULW_LOOP_STEER: {}\nulw-loop steer: {}\nomo.ulw-loop.steer: {}\nthanks",
        add("Docs"),
        add("Bench"),
        json!([add("Lint"), add("Fmt")]),
    );
    // When the prompt reaches the hook.
    let hook = UlwLoopExtension::default();
    let (text, warning) = hook.transform_user_input(dir.path(), "s", &prompt, false);
    // Then every form is applied to the plan, each line of the note says so, and the ledger
    // records the prompt as the source even though the proposals named another.
    assert_eq!(warning, None);
    let text = text.expect("a note");
    assert!(text.starts_with(&prompt));
    assert_eq!(text.matches(": applied.").count(), 3, "{text}");
    let titles = story_titles(dir.path());
    for title in ["Docs", "Bench", "Lint", "Fmt"] {
        assert!(titles.iter().any(|t| t == title), "{title} in {titles:?}");
    }
    let ledger = std::fs::read_to_string(
        session_dir(dir.path(), "s")
            .expect("scope")
            .join("ledger.jsonl"),
    )
    .expect("ledger");
    let sources: Vec<Value> = ledger
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|entry| entry["kind"] == "steering_accepted")
        .map(|entry| entry["steering"]["source"].clone())
        .collect();
    assert_eq!(sources.len(), 4);
    assert!(sources.iter().all(|source| source == "user_prompt_submit"));
}

#[test]
fn malformed_or_unappliable_directives_are_reported_in_the_note() {
    // Given a started plan, and a directory without any plan.
    let dir = tempfile::tempdir().expect("dir");
    started_plan(dir.path());
    let empty = tempfile::tempdir().expect("dir");
    let hook = UlwLoopExtension::default();
    // When a prompt carries broken JSON.
    let (text, warning) =
        hook.transform_user_input(dir.path(), "s", "OMO_ULW_LOOP_STEER: {\"kind\": ", false);
    // Then the note says it was not applied and why, and the plan keeps its one story.
    let text = text.expect("a note");
    assert!(text.contains("not applied"), "{text}");
    assert!(text.contains("could not be parsed"), "{text}");
    assert_eq!(warning, None);
    assert_eq!(story_titles(dir.path()).len(), 1);
    // When a directive arrives for a session without a plan.
    let (text, warning) = hook.transform_user_input(
        empty.path(),
        "s",
        "ulw-loop steer: {\"kind\":\"annotate_ledger\"}",
        false,
    );
    // Then the note and the warning name the missing plan, and nothing is created.
    assert!(text.expect("a note").contains("ULW_LOOP_PLAN_MISSING"));
    assert!(
        warning
            .expect("a warning")
            .contains("ULW_LOOP_PLAN_MISSING")
    );
    assert!(!empty.path().join(".omo/ulw-loop").exists());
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

/// The run ids `observer` offers for `read`, answering each offer with `recorded`.
fn offered(observer: &RunCompletion, read: &PlanRead, recorded: bool) -> Vec<String> {
    let mut ids = Vec::new();
    observer.observe(read, |run_id| {
        ids.push(run_id.to_owned());
        recorded
    });
    ids
}

#[test]
fn run_completion_is_reported_once_and_never_for_an_inherited_run() {
    let created = "2026-12-02T08:00:00.000Z";
    let observer = RunCompletion::default();
    let open = PlanRead::Plan(typed(plan(created, "in_progress", "pending", false)));
    assert!(offered(&observer, &open, true).is_empty());
    let complete = PlanRead::Plan(typed(plan(created, "complete", "pass", true)));
    assert_eq!(
        offered(&observer, &complete, true),
        [format!("ulw-loop:{created}")]
    );
    assert!(offered(&observer, &complete, true).is_empty());

    let inherited = RunCompletion::default();
    assert!(offered(&inherited, &complete, true).is_empty());
}

#[test]
fn a_completion_the_lifecycle_did_not_record_is_offered_again() {
    // Given a run seen open and then complete, and a lifecycle that is not bound yet.
    let created = "2026-12-02T08:00:00.000Z";
    let observer = RunCompletion::default();
    let open = PlanRead::Plan(typed(plan(created, "in_progress", "pending", false)));
    assert!(offered(&observer, &open, true).is_empty());
    let complete = PlanRead::Plan(typed(plan(created, "complete", "pass", true)));
    assert_eq!(
        offered(&observer, &complete, false),
        [format!("ulw-loop:{created}")]
    );
    // When the next read finds the lifecycle bound, then the completion is reported, and once.
    assert_eq!(
        offered(&observer, &complete, true),
        [format!("ulw-loop:{created}")]
    );
    assert!(offered(&observer, &complete, true).is_empty());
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
    let PlanRead::Plan(chosen) = read_plan(dir.path(), "qa7") else {
        panic!("plan expected");
    };
    assert_eq!(chosen.goals.len(), 2);
    assert!(is_active(&chosen));

    std::fs::write(scope.join("goals.json"), "{\"version\": 2}").expect("bad");
    assert!(
        matches!(read_plan(dir.path(), "qa7"), PlanRead::Plan(_)),
        "record still wins"
    );
    let empty = tempfile::tempdir().expect("dir");
    assert_eq!(read_plan(empty.path(), "qa7"), PlanRead::Missing);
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

#[test]
fn a_cached_plan_the_store_rejects_is_invalid_for_the_hook_too() {
    // Given a goals.json that is JSON with a goals array but whose story is not a valid story
    // (no id), and no revision record.
    let dir = tempfile::tempdir().expect("dir");
    let scope = session_dir(dir.path(), "s").expect("scope");
    std::fs::create_dir_all(&scope).expect("mkdir");
    std::fs::write(
        scope.join("goals.json"),
        json!({"version": 1, "goals": [{"status": "pending"}]}).to_string(),
    )
    .expect("write");
    // When the hook reads it.
    // Then it reads it as the CLI does: not a plan, so no run is active.
    assert_eq!(read_plan(dir.path(), "s"), PlanRead::Invalid);
}

#[test]
fn a_final_story_whose_criteria_pass_is_active_until_its_gate_checkpoint() {
    // Given the last story in progress with every criterion passing and no aggregate completion.
    let plan = typed(plan(
        "2026-12-01T00:00:00.000Z",
        "in_progress",
        "pass",
        false,
    ));
    // When the run is weighed.
    // Then it is still active: the completing checkpoint with its quality gate is due.
    assert!(is_active(&plan));
    // And once the aggregate completes it is not.
    let done = typed(plan_value_complete());
    assert!(!is_active(&done));
}

fn plan_value_complete() -> Value {
    plan("2026-12-01T00:00:00.000Z", "complete", "pass", true)
}

#[test]
fn the_fingerprint_is_needed_only_for_a_clean_turn_on_an_active_run() {
    // Given no pending decision, an inactive run, an errored turn and a clean active turn.
    let engine = LoopEngine::default();
    assert!(!engine.needs_fingerprint("s"));
    engine.on_agent_end("s", clean(), false, RunState::default);
    assert!(!engine.needs_fingerprint("s"), "inactive run");
    engine.on_agent_end("s", turn("error", false, false), false, || active_run("a"));
    assert!(!engine.needs_fingerprint("s"), "errored turn");
    // When a clean turn on an active run ends.
    engine.on_agent_end("s", clean(), false, || active_run("a"));
    // Then a fingerprint is worth computing.
    assert!(engine.needs_fingerprint("s"));
}

#[test]
fn forgetting_a_session_drops_its_counters() {
    // Given a session that reached the continuation cap.
    let engine = LoopEngine::default();
    for round in 0..CONTINUATION_CAP {
        settle(&engine, active_run(&format!("state {round}")), None);
    }
    assert!(engine.tracks("s"));
    // When the session is forgotten (session shutdown).
    engine.forget("s");
    // Then nothing is kept for it.
    assert!(!engine.tracks("s"));
}

#[test]
fn eval_results_refresh_the_run_state() {
    // Given the code-mode default where bash runs inside eval.
    // Then an eval result refreshes the cached run like a bash result does.
    assert!(refreshes_run_state("eval"));
    assert!(refreshes_run_state("bash"));
    assert!(!refreshes_run_state("read"));
}

#[test]
fn ulw_loop_yields_to_plan_continuation_only_while_it_is_enabled() {
    // Given continuable ulw-execute work for session S.
    let dir = tempfile::tempdir().expect("dir");
    let plan_path = ".omo/plans/release-prep.md";
    let write = |relative: &str, text: &str| {
        let path = dir.path().join(relative);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, text).expect("write");
    };
    write(
        ".omo/boulder.json",
        &json!({"schema_version": 2, "active_work_id": "rel-2", "works": {"rel-2": {
            "work_id": "rel-2", "active_plan": plan_path, "plan_name": "release-prep",
            "session_ids": ["senpi:S"], "status": "active",
            "started_at": "2026-12-01T00:00:00.000Z"}}})
        .to_string(),
    );
    write(plan_path, "# Release\n\n## TODOs\n\n- [ ] 1. bump\n");
    let runtime = ExtensionRuntime::default();
    // When plan continuation is enabled, ulw-loop yields.
    assert!(yields_to_plan_continuation(&runtime, dir.path(), "S"));
    // When its disable flag is set, nothing would continue that work, so ulw-loop does not yield.
    runtime.set_flag(PLAN_DISABLE_FLAG, FlagValue::Boolean(true));
    assert!(!yields_to_plan_continuation(&runtime, dir.path(), "S"));
}
