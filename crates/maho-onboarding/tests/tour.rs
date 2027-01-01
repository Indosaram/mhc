//! Given/when/then tests for the onboarding tour (spec profile-config-onboarding.md §4.13).

use maho_ext_api::Extension as _;
use maho_ext_api::{
    CustomMessage, DeliverAs, EventBus, ExtensionApi, ExtensionRuntime, ExtensionSessionProfile,
    LoadedExtension, SendMessageOptions, SourceInfo, ToolContent, ToolExposure,
};
use maho_onboarding::tour::desktop::{self, Emitter};
use maho_onboarding::tour::scan::{ScanOptions, Source, scan};
use maho_onboarding::tour::state::{CLAIM_FILE, COMPLETION_FILE, iso_time};
use maho_onboarding::tour::text::{self, BOOTSTRAP_TYPE, CONTEXT_TYPE, HISTORY_TYPE, WIDGET_KEY};
use maho_onboarding::tour::tools::{self, ApplyOutcome, FactApplier, FactRecord};
use maho_onboarding::tour::understand::{
    Candidate, CandidateStore, ModelFuture, Progress, RunControl, TourModel, UnderstandLimits,
    understand,
};
use maho_onboarding::tour::{
    Environment, HistorySettings, MessageSink, ProcessProbe, Tour, TourConfig, TourExtension,
    TourSettings, TourState, Welcome, state_dir,
};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tokio::sync::mpsc;

const WAIT: Duration = Duration::from_secs(20);
const SKILLS: &str = "/opt/mhc/skills";
#[cfg(windows)]
const WORK_ALPHA: &str = r"C:\work\alpha";
#[cfg(not(windows))]
const WORK_ALPHA: &str = "/work/alpha";

#[derive(Default)]
struct Pids {
    alive: Mutex<HashSet<u32>>,
    starts: Mutex<HashMap<u32, String>>,
}

fn probe(pids: &Arc<Pids>, own_pid: u32) -> ProcessProbe {
    let (alive, starts) = (Arc::clone(pids), Arc::clone(pids));
    ProcessProbe {
        alive: Arc::new(move |pid| alive.alive.lock().expect("pids").contains(&pid)),
        start_identity: Arc::new(move |pid| starts.starts.lock().expect("pids").get(&pid).cloned()),
        own_pid,
    }
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).expect("read")).expect("json")
}

fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

#[derive(Default)]
struct Widget(Mutex<Vec<Option<String>>>);

impl Welcome for Widget {
    fn show(&self, line: Option<&str>) {
        self.0.lock().expect("widget").push(line.map(str::to_owned));
    }
}

impl Widget {
    fn last(&self) -> Option<Option<String>> {
        self.0.lock().expect("widget").last().cloned()
    }
}

type Sent = (CustomMessage, SendMessageOptions);

fn sink() -> (MessageSink, mpsc::UnboundedReceiver<Sent>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let sink: MessageSink = Arc::new(move |message, options| {
        tx.send((message, options))
            .map_err(|error| error.to_string())
    });
    (sink, rx)
}

fn text_of(message: &CustomMessage) -> &str {
    match &message.content[0] {
        ToolContent::Text { text, .. } => text,
        ToolContent::Image { .. } => panic!("not text"),
    }
}

fn identity(text: &str) -> String {
    text.to_owned()
}

fn scan_options(homes: Vec<(Source, PathBuf)>) -> ScanOptions {
    let mut options = ScanOptions::new(homes, Arc::new(identity));
    options.excluded.clear();
    options
}

fn tour(agent_dir: &Path, homes: Vec<(Source, PathBuf)>) -> Arc<Tour> {
    Arc::new(Tour::new(TourConfig {
        state: TourState::new(state_dir(agent_dir), ProcessProbe::default()),
        skills_root: PathBuf::from(SKILLS),
        scan: scan_options(homes),
        history: HistorySettings::default(),
    }))
}

const TUI: Environment = Environment {
    eligible: true,
    tui: true,
    onboard_flag: false,
};

fn claude_transcript(home: &Path, cwd: &str, id: &str, request: &str, reply: &str) {
    let dir = home.join("projects").join("work-alpha");
    std::fs::create_dir_all(&dir).expect("dir");
    let lines = [
        json!({"type": "user", "sessionId": id, "cwd": cwd, "timestamp": "2026-12-01T10:00:00.000Z",
               "message": {"role": "user", "content": request}}),
        json!({"type": "assistant", "sessionId": id, "cwd": cwd, "timestamp": "2026-12-01T10:01:00.000Z",
        "message": {"role": "assistant", "model": "fixture-model", "content": [
            {"type": "text", "text": reply},
            {"type": "tool_use", "name": "Edit", "input": {"file_path": format!("{cwd}/src/lib.rs")}}
        ]}}),
    ];
    let body: Vec<String> = lines.iter().map(Value::to_string).collect();
    std::fs::write(dir.join(format!("{id}.jsonl")), body.join("\n") + "\n").expect("write");
}

fn two_sessions(home: &Path) {
    claude_transcript(
        home,
        WORK_ALPHA,
        "s-one",
        "add a retry flag to the fetcher",
        "Added --retry.",
    );
    claude_transcript(
        home,
        WORK_ALPHA,
        "s-two",
        "write tests for the fetcher",
        "Tests pass.",
    );
}

#[test]
fn claim_on_empty_state_records_owner_and_blocks_a_second_live_claimant() {
    // given an empty state dir and two live processes
    let dir = tempfile::tempdir().expect("tmp");
    let pids = Arc::new(Pids::default());
    pids.alive.lock().expect("pids").extend([100, 200]);
    let first = TourState::new(dir.path().join("s"), probe(&pids, 100));
    let second = TourState::new(dir.path().join("s"), probe(&pids, 200));
    // when the first claims
    assert!(first.claim().expect("claim").is_some());
    // then the marker carries claimedAt, version 2 and the owner pid
    let marker = read_json(&first.claim_path());
    assert!(marker["claimedAt"].is_string());
    assert_eq!(marker["version"], 2);
    assert_eq!(marker["owner"]["pid"], 100);
    // and the second claimant is turned away while the tour is in progress
    assert!(second.claim().expect("claim").is_none());
    assert!(second.in_progress());
}

#[test]
fn a_gone_or_reused_pid_is_taken_over_leaving_only_the_marker() {
    // given a claim by pid 100 that has died
    let dir = tempfile::tempdir().expect("tmp");
    let pids = Arc::new(Pids::default());
    pids.alive.lock().expect("pids").insert(200);
    let state_dir = dir.path().join("s");
    let owner = TourState::new(state_dir.clone(), probe(&pids, 100));
    assert!(owner.claim().expect("claim").is_some());
    // when another process claims
    let taker = TourState::new(state_dir.clone(), probe(&pids, 200));
    assert!(taker.claim().expect("claim").is_some());
    // then it owns the marker and no lock or staging file is left behind
    assert_eq!(read_json(&taker.claim_path())["owner"]["pid"], 200);
    assert_eq!(entries(&state_dir), vec![CLAIM_FILE.to_owned()]);

    // given a live pid 300 whose start identity changed since it claimed (pid reuse)
    let reused = tempfile::tempdir().expect("tmp");
    pids.alive.lock().expect("pids").insert(300);
    pids.starts
        .lock()
        .expect("pids")
        .insert(300, "boot-a".into());
    let before = TourState::new(reused.path().to_path_buf(), probe(&pids, 300));
    assert!(before.claim().expect("claim").is_some());
    pids.starts
        .lock()
        .expect("pids")
        .insert(300, "boot-b".into());
    // when another process claims, then the reused pid's marker is taken over
    let after = TourState::new(reused.path().to_path_buf(), probe(&pids, 200));
    assert!(after.claim().expect("claim").is_some());
}

#[test]
fn an_ownerless_claim_expires_after_twelve_hours() {
    let pids = Arc::new(Pids::default());
    for (age_hours, expected_in_progress) in [(1u64, true), (13, false)] {
        // given an ownerless marker of the given age
        let dir = tempfile::tempdir().expect("tmp");
        let state = TourState::new(dir.path().to_path_buf(), probe(&pids, 400));
        let claimed = SystemTime::now() - Duration::from_secs(age_hours * 3600);
        std::fs::write(
            state.claim_path(),
            json!({"claimedAt": iso_time(claimed), "version": 2, "nonce": "n"}).to_string(),
        )
        .expect("write");
        // then it is in progress only while young, and claimable once old
        assert_eq!(state.in_progress(), expected_in_progress, "{age_hours}h");
        assert_eq!(
            state.claim().expect("claim").is_some(),
            !expected_in_progress,
            "{age_hours}h"
        );
    }
}

#[test]
fn an_older_format_marker_means_completed_and_is_never_taken_over() {
    // given a marker without claimedAt
    let dir = tempfile::tempdir().expect("tmp");
    let state = TourState::new(dir.path().to_path_buf(), ProcessProbe::default());
    let content = json!({"completedAt": "2025-11-03T08:30:00.000Z", "version": 1}).to_string();
    std::fs::write(state.claim_path(), &content).expect("write");
    // then it reads completed at that time
    let snapshot = state.snapshot();
    assert!(snapshot.completed);
    assert_eq!(
        snapshot.completed_at.as_deref(),
        Some("2025-11-03T08:30:00.000Z")
    );
    assert!(!snapshot.in_progress);
    // and a claim leaves it untouched
    assert!(state.claim().expect("claim").is_none());
    assert_eq!(
        std::fs::read_to_string(state.claim_path()).expect("read"),
        content
    );
}

#[test]
fn completion_after_a_claim_ends_the_tour() {
    // given a claimed tour
    let dir = tempfile::tempdir().expect("tmp");
    let state = TourState::new(dir.path().to_path_buf(), ProcessProbe::default());
    assert!(state.claim().expect("claim").is_some());
    // when it completes
    state.complete().expect("complete");
    // then it is completed, not in progress, and cannot be claimed again
    let snapshot = state.snapshot();
    assert!(snapshot.completed && !snapshot.in_progress);
    assert!(state.claim().expect("claim").is_none());
    assert_eq!(read_json(&state.completion_path())["version"], 2);
}

#[test]
fn session_start_shows_the_welcome_only_before_any_tour() {
    let dir = tempfile::tempdir().expect("tmp");
    let tour = tour(dir.path(), Vec::new());
    let (sink, _rx) = sink();
    // given an empty state, when the TUI session starts, then the welcome names mhc
    let widget = Widget::default();
    tour.session_start(TUI, "s1", &widget, &sink)
        .expect("start");
    let line = widget.last().flatten().expect("welcome shown");
    assert!(line.contains("mhc"));
    // given a completion record, then no widget is set
    tour.config.state.complete().expect("complete");
    let widget = Widget::default();
    tour.session_start(TUI, "s2", &widget, &sink)
        .expect("start");
    assert_eq!(widget.last(), None);
    assert_eq!(WIDGET_KEY, "omo-onboarding");
}

#[tokio::test]
async fn only_a_real_prompt_gets_the_first_launch_context_once_per_branch() {
    let dir = tempfile::tempdir().expect("tmp");
    let tour = tour(dir.path(), Vec::new());
    let widget = Widget::default();
    // given extension- and delivery-triggered turns, then nothing is added or claimed
    for trigger in ["extension", "delivery"] {
        assert!(
            tour.before_agent_start(TUI, trigger, false, "s1", &|| false, &widget)
                .is_none()
        );
    }
    assert!(!tour.config.state.claim_path().exists());
    // when the person prompts, then a hidden context opens with "Answer fully;"
    let message = tour
        .before_agent_start(TUI, "prompt", false, "s1", &|| false, &widget)
        .expect("context");
    assert_eq!(message.custom_type, CONTEXT_TYPE);
    assert!(!message.display);
    assert!(text_of(&message).starts_with("Answer fully;"));
    assert!(text_of(&message).contains(&format!("{SKILLS}/onboarding/SKILL.md")));
    // and a second prompt in the same branch gets nothing
    assert!(
        tour.before_agent_start(TUI, "prompt", false, "s1", &|| true, &widget)
            .is_none()
    );
}

#[tokio::test]
async fn the_branch_is_read_only_when_its_answer_decides_the_context() {
    let calls = std::cell::Cell::new(0);
    let check = |answer: bool| {
        let calls = &calls;
        move || {
            calls.set(calls.get() + 1);
            answer
        }
    };
    let dir = tempfile::tempdir().expect("tmp");
    let first = tour(dir.path(), Vec::new());
    let widget = Widget::default();
    let off = Environment {
        eligible: false,
        ..TUI
    };
    // given a turn that is not a prompt, or an ineligible session, then the branch is not read
    assert!(
        first
            .before_agent_start(TUI, "extension", false, "s1", &check(false), &widget)
            .is_none()
    );
    assert!(
        first
            .before_agent_start(off, "prompt", true, "s1", &check(false), &widget)
            .is_none()
    );
    assert_eq!(calls.get(), 0);
    // given a claimable preview, then the branch is read once and decides the context
    assert!(
        first
            .before_agent_start(TUI, "prompt", true, "s1", &check(true), &widget)
            .is_none()
    );
    assert!(
        first
            .before_agent_start(TUI, "prompt", true, "s1", &check(false), &widget)
            .is_some()
    );
    assert_eq!(calls.get(), 2);
    // given a real prompt whose branch already holds the context, then it still claims, reads
    // the branch once, and adds nothing
    assert!(
        first
            .before_agent_start(TUI, "prompt", false, "s1", &check(true), &widget)
            .is_none()
    );
    assert!(first.has_pending_run());
    assert_eq!(calls.get(), 3);
    // given a pending run, then a preview answers without reading the branch
    assert!(
        first
            .before_agent_start(TUI, "prompt", true, "s1", &check(false), &widget)
            .is_none()
    );
    assert_eq!(calls.get(), 3);
    // given a completed tour in a fresh process, then neither a preview nor a prompt reads it
    first.config.state.complete().expect("complete");
    let fresh = tour(dir.path(), Vec::new());
    assert!(
        fresh
            .before_agent_start(TUI, "prompt", true, "s2", &check(false), &widget)
            .is_none()
    );
    assert!(
        fresh
            .before_agent_start(TUI, "prompt", false, "s2", &check(false), &widget)
            .is_none()
    );
    assert_eq!(calls.get(), 3);
}

#[tokio::test]
async fn onboard_sends_the_bootstrap_and_later_prompts_are_unforced() {
    let dir = tempfile::tempdir().expect("tmp");
    let tour = tour(dir.path(), Vec::new());
    let (sink, mut rx) = sink();
    let widget = Widget::default();
    let forced = Environment {
        onboard_flag: true,
        ..TUI
    };
    // when the session starts with --onboard
    tour.session_start(forced, "s1", &widget, &sink)
        .expect("start");
    // then a hidden bootstrap is sent as a turn-triggering follow-up and the widget is cleared
    let (message, options) = rx.try_recv().expect("bootstrap");
    assert_eq!(message.custom_type, BOOTSTRAP_TYPE);
    assert!(!message.display);
    assert!(options.trigger_turn);
    assert_eq!(options.deliver_as, Some(DeliverAs::FollowUp));
    assert!(text_of(&message).starts_with(&format!("Follow {SKILLS}/onboarding/SKILL.md.")));
    assert_eq!(widget.last(), Some(None));
    // and a later prompt in the same process gets the unforced opening
    let context = tour
        .before_agent_start(forced, "prompt", false, "s1", &|| false, &widget)
        .expect("context");
    assert!(text_of(&context).starts_with("Answer fully;"));
}

#[test]
fn a_forced_prompt_uses_the_tour_opening() {
    assert!(
        text::context_text(Path::new(SKILLS), true).starts_with(&format!(
            "Follow {SKILLS}/onboarding/SKILL.md. Tour using their message."
        ))
    );
}

#[tokio::test]
async fn a_preview_matches_the_real_prompt_without_touching_state() {
    let dir = tempfile::tempdir().expect("tmp");
    let home = tempfile::tempdir().expect("tmp");
    two_sessions(home.path());
    let tour = tour(
        dir.path(),
        vec![(Source::ClaudeAgent, home.path().to_path_buf())],
    );
    let widget = Widget::default();
    // when a preview runs
    let preview = tour
        .before_agent_start(TUI, "prompt", true, "s1", &|| false, &widget)
        .expect("preview");
    // then nothing was claimed
    assert!(entries(tour.config.state.dir()).is_empty());
    assert!(!tour.has_pending_run());
    // and the real prompt returns the same content
    let real = tour
        .before_agent_start(TUI, "prompt", false, "s1", &|| false, &widget)
        .expect("real");
    assert_eq!(text_of(&preview), text_of(&real));
}

#[test]
fn unusable_ends_are_recognised() {
    let assistant = |extra: Value| {
        let mut message = json!({"role": "assistant", "stopReason": "stop", "content": []});
        if let (Some(message), Value::Object(extra)) = (message.as_object_mut(), extra) {
            message.extend(extra);
        }
        message
    };
    let abort_result = json!({"role": "toolResult", "isError": true,
                              "content": [{"type": "text", "text": "Operation aborted"}]});
    let cases = [
        (vec![], false, true),
        (vec![assistant(json!({"stopReason": "error"}))], false, true),
        (
            vec![assistant(json!({"stopReason": "aborted"}))],
            false,
            true,
        ),
        (
            vec![assistant(json!({"stopDetails": {"type": "refusal"}}))],
            false,
            true,
        ),
        (vec![assistant(json!({}))], true, true),
        (vec![assistant(json!({})), abort_result], false, true),
        (vec![assistant(json!({}))], false, false),
    ];
    for (index, (messages, aborted, expected)) in cases.into_iter().enumerate() {
        assert_eq!(
            maho_onboarding::tour::run::unusable_end(&messages, aborted),
            expected,
            "case {index}"
        );
    }
}

#[tokio::test]
async fn an_unusable_run_is_released_and_a_good_one_completes() {
    let dir = tempfile::tempdir().expect("tmp");
    let tour = tour(dir.path(), Vec::new());
    let widget = Widget::default();
    let claim = tour.config.state.claim_path();
    let start = |session: &str| {
        tour.before_agent_start(TUI, "prompt", false, session, &|| false, &widget)
            .expect("context");
        tour.agent_start(session);
    };
    // given a run whose turn fails but will be retried, then the claim stays until settle
    start("s1");
    tour.agent_end("s1", true, true, TUI, &widget).expect("end");
    assert!(claim.exists());
    tour.agent_settled("s1", TUI, &widget).expect("settle");
    assert!(!claim.exists());
    assert_eq!(widget.last(), Some(Some(text::welcome_line())));
    // given a failed end that will not be retried, then it is released at once
    start("s2");
    tour.agent_end("s2", true, false, TUI, &widget)
        .expect("end");
    assert!(!claim.exists());
    // given a good end, then settling writes the completion record
    start("s3");
    tour.agent_end("s3", false, false, TUI, &widget)
        .expect("end");
    assert_eq!(
        tour.agent_settled("s3", TUI, &widget).expect("settle"),
        None
    );
    assert!(tour.config.state.completion_path().exists());
    assert!(tour.config.state.snapshot().completed);
}

#[tokio::test]
async fn abort_shutdown_and_rejected_input_release_so_the_next_prompt_claims_again() {
    let dir = tempfile::tempdir().expect("tmp");
    let tour = tour(dir.path(), Vec::new());
    let widget = Widget::default();
    let claim = tour.config.state.claim_path();
    for (index, release) in ["abort", "shutdown", "rejected"].into_iter().enumerate() {
        let session = format!("s{index}");
        // given a claimed prompt
        assert!(
            tour.before_agent_start(TUI, "prompt", false, &session, &|| false, &widget)
                .is_some(),
            "{release}"
        );
        assert!(claim.exists());
        // when the session aborts, shuts down, or the input is rejected before start
        match release {
            "rejected" => tour.input_rejected(&session, TUI, &widget),
            _ => tour.session_ended(&session, TUI, &widget),
        }
        .expect("release");
        // then the claim is gone and the run forgotten
        assert!(!claim.exists(), "{release}");
        assert!(!tour.has_pending_run());
    }
}

#[tokio::test]
async fn the_disable_flag_turns_the_tour_off() {
    let dir = tempfile::tempdir().expect("tmp");
    let tour = tour(dir.path(), Vec::new());
    let (sink, mut rx) = sink();
    let widget = Widget::default();
    let off = Environment {
        eligible: false,
        tui: true,
        onboard_flag: true,
    };
    tour.session_start(off, "s1", &widget, &sink)
        .expect("start");
    assert!(
        tour.before_agent_start(off, "prompt", false, "s1", &|| false, &widget)
            .is_none()
    );
    assert_eq!(widget.last(), None);
    assert!(rx.try_recv().is_err());
    assert!(entries(tour.config.state.dir()).is_empty());
}

#[tokio::test]
async fn history_waits_for_consent_and_then_goes_to_the_next_turn() {
    // given two recent Claude Code transcripts
    let dir = tempfile::tempdir().expect("tmp");
    let home = tempfile::tempdir().expect("tmp");
    two_sessions(home.path());
    let tour = tour(
        dir.path(),
        vec![(Source::ClaudeAgent, home.path().to_path_buf())],
    );
    let (sink, mut rx) = sink();
    let widget = Widget::default();
    // given consent outside a claimed run of this session, then no history starts
    assert!(!tour.history_consented("s1", &sink));
    // when the first prompt claims the tour
    tour.before_agent_start(TUI, "prompt", false, "s1", &|| false, &widget)
        .expect("context");
    // then the claim alone starts nothing, and consent from another session starts nothing
    assert!(!tour.history_consented("other", &sink));
    assert!(rx.try_recv().is_err());
    // when the person accepts the tour and consents, then the history scan starts once
    assert!(tour.history_consented("s1", &sink));
    assert!(!tour.history_consented("s1", &sink));
    // then the history arrives as a hidden next-turn message that does not trigger a turn
    let (message, options) = tokio::time::timeout(WAIT, rx.recv())
        .await
        .expect("in time")
        .expect("history");
    assert_eq!(message.custom_type, HISTORY_TYPE);
    assert!(!message.display);
    assert!(!options.trigger_turn);
    assert_eq!(options.deliver_as, Some(DeliverAs::NextTurn));
    let line = text_of(&message);
    assert!(line.contains("2 shown"));
    assert!(line.contains("onboarding_session_history"));
    assert!(line.contains(WORK_ALPHA));
    assert!(line.contains("add a retry flag"));
}

/// Replaces every `sk-` key with at least 20 alphanumerics after it, like a real redactor that
/// recognises a token only when it is whole.
fn redact_keys(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("sk-") {
        out.push_str(&rest[..at]);
        let tail = &rest[at + 3..];
        let len = tail
            .find(|c: char| !c.is_ascii_alphanumeric())
            .unwrap_or(tail.len());
        if len >= 20 {
            out.push_str("[redacted]");
        } else {
            out.push_str(&rest[at..at + 3 + len]);
        }
        rest = &tail[len..];
    }
    out.push_str(rest);
    out
}

#[test]
fn a_secret_cut_by_the_clip_is_still_redacted() {
    // given a first request whose key straddles the 1000-character clip boundary
    let home = tempfile::tempdir().expect("tmp");
    let key = "sk-ABCDEFGHIJKLMNOPQRSTUVWXYZ0123";
    let request = format!("{} {key} tail", "a".repeat(990));
    claude_transcript(home.path(), WORK_ALPHA, "s-key", &request, "Done.");
    let mut options = ScanOptions::new(
        vec![(Source::ClaudeAgent, home.path().to_path_buf())],
        Arc::new(redact_keys),
    );
    options.excluded.clear();
    // when the transcript is digested
    let report = scan("redact-fixture", &options);
    let first = report.digests[0]
        .first_request
        .clone()
        .expect("first request");
    // then no part of the key survives
    assert!(!first.contains("sk-ABCDE"), "{first}");
}

#[test]
fn empty_homes_give_no_history_line() {
    let home = tempfile::tempdir().expect("tmp");
    let report = scan(
        "empty",
        &scan_options(vec![(Source::ClaudeAgent, home.path().to_path_buf())]),
    );
    assert_eq!(text::history_text(&report), None);
}

#[test]
fn session_history_rejects_bad_parameters_and_lists_a_fixture_scan() {
    for bad in [
        json!({"workspace_root": ""}),
        json!({"recent_days": 0}),
        json!({"recent_days": 366}),
        json!({"recent_days": 1.5}),
        json!({"extra": true}),
        json!("not an object"),
    ] {
        assert!(tools::history_params(&bad).is_err(), "{bad}");
    }
    assert_eq!(
        tools::history_params(&json!({"workspace_root": "/work", "recent_days": 7}))
            .expect("valid")
            .recent_days,
        Some(7)
    );
    // given a fixture home, when the tool scans
    let state = tempfile::tempdir().expect("tmp");
    let home = tempfile::tempdir().expect("tmp");
    two_sessions(home.path());
    let report = scan(
        "tui-fixture",
        &scan_options(vec![(Source::ClaudeAgent, home.path().to_path_buf())]),
    );
    let result = tools::session_history_result(state.path(), &report);
    // then the digests file holds one line per session and the output names everything
    let file = state
        .path()
        .join("onboarding")
        .join("scans")
        .join("tui-fixture")
        .join("digests.jsonl");
    assert_eq!(
        std::fs::read_to_string(&file)
            .expect("digests")
            .lines()
            .count(),
        2
    );
    let text = match &result.content[0] {
        maho_ext_api::ContentBlock::Text(text) => text.text.clone(),
        _ => panic!("text"),
    };
    assert!(text.starts_with("scan tui-fixture"));
    assert!(text.contains("projects: found 1, read 1"));
    assert!(text.contains("sessions: found 2, read 2"));
    assert!(text.contains(&format!("- {WORK_ALPHA} (claudeAgent) 2 thread(s)")));
    assert!(text.contains(&format!("Digests (2) in {}:", file.display())));
    assert_eq!(result.details["digestCount"], 2);
}

#[test]
fn digest_files_are_private_and_old_scan_dirs_are_removed() {
    use maho_onboarding::tour::scan::{KEPT_SCAN_DIRS, write_digests};
    let state = tempfile::tempdir().expect("tmp");
    let home = tempfile::tempdir().expect("tmp");
    two_sessions(home.path());
    let options = scan_options(vec![(Source::ClaudeAgent, home.path().to_path_buf())]);
    let base = SystemTime::now() - Duration::from_secs(3_600);
    // given more scans than are kept, each older than the next
    let total = KEPT_SCAN_DIRS + 3;
    for index in 0..total {
        let report = scan(&format!("scan-{index:02}"), &options);
        let file = write_digests(state.path(), &report).expect("write");
        std::fs::File::options()
            .write(true)
            .open(&file)
            .expect("open")
            .set_modified(base + Duration::from_secs(index as u64))
            .expect("mtime");
    }
    // then only the newest scan directories remain, the latest included
    let kept = entries(&state.path().join("onboarding/scans"));
    let expected: Vec<String> = (total - KEPT_SCAN_DIRS..total)
        .map(|index| format!("scan-{index:02}"))
        .collect();
    assert_eq!(kept, expected);
    // and the digests file is readable by its owner only
    #[cfg(unix)]
    {
        use maho_onboarding::tour::scan::digests_path;
        use std::os::unix::fs::PermissionsExt as _;
        let latest = digests_path(state.path(), &format!("scan-{:02}", total - 1));
        let mode = std::fs::metadata(latest)
            .expect("meta")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

#[test]
fn the_desktop_scan_cache_keeps_only_the_newest_reports() {
    use maho_onboarding::tour::extension::KEPT_SCANS;
    let dir = tempfile::tempdir().expect("tmp");
    let extension = extension(dir.path(), Vec::new());
    let shared = extension.shared();
    let options = scan_options(Vec::new());
    // given more scans than the cache keeps
    for index in 0..=KEPT_SCANS {
        shared.remember_scan(scan(&format!("desktop-{index}"), &options));
    }
    // then the oldest one is forgotten and the newest are still answered
    assert!(shared.scan_report("desktop-0").is_none());
    assert!(shared.scan_report("desktop-1").is_some());
    assert!(
        shared
            .scan_report(&format!("desktop-{KEPT_SCANS}"))
            .is_some()
    );
}

struct ScriptedModel {
    calls: AtomicUsize,
    reply: Result<String, String>,
}

impl TourModel for ScriptedModel {
    fn complete(&self, _system: String, _user: String) -> ModelFuture {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let reply = self.reply.clone();
        Box::pin(async move { reply })
    }
}

fn fixture_digests() -> Vec<maho_onboarding::tour::scan::Digest> {
    let home = tempfile::tempdir().expect("tmp");
    two_sessions(home.path());
    scan(
        "u",
        &scan_options(vec![(Source::ClaudeAgent, home.path().to_path_buf())]),
    )
    .digests
}

#[tokio::test]
async fn understanding_needs_consent_and_lists_cited_candidates() {
    // given no consent, then the call is refused before any model is involved
    let model = ScriptedModel {
        calls: AtomicUsize::new(0),
        reply: Ok(String::new()),
    };
    for params in [
        json!({}),
        json!({"consent": false}),
        json!({"consent": "yes"}),
    ] {
        assert!(tools::understand_params(&params).is_err());
    }
    assert_eq!(model.calls.load(Ordering::SeqCst), 0);
    assert!(tools::understand_params(&json!({"consent": true, "model": "a/b"})).is_ok());

    // given a model proposing three facts, each citing both sessions
    let digests = fixture_digests();
    let keys: Vec<String> = digests.iter().map(|digest| digest.key.clone()).collect();
    let reply: Vec<String> = ["Uses retries", "Writes tests first", "Prefers short flags"]
        .iter()
        .map(|text| json!({"text": text, "about": null, "sessions": keys}).to_string())
        .collect();
    let model = ScriptedModel {
        calls: AtomicUsize::new(0),
        reply: Ok(reply.join("\n")),
    };
    let result = understand(
        "u-1".into(),
        &digests,
        &model,
        UnderstandLimits::default(),
        &RunControl::default(),
        &|_: usize, _: Progress| {},
    )
    .await;
    // then the output lists them in the quoted shape
    let rendered = result.render();
    let lines: Vec<&str> = rendered.lines().collect();
    assert_eq!(lines[0], "understanding u-1");
    assert!(lines.contains(&"3 candidate facts (nothing is saved yet):"));
    assert_eq!(
        lines.iter().filter(|line| line.starts_with("- [")).count(),
        3
    );
    assert!(lines.contains(&"- [c1] (project, from 2 sessions) Uses retries"));
    assert!(result.details().get("fallback").is_none());

    // given a model that fails twice, then the run falls back to the scan only
    let failing = ScriptedModel {
        calls: AtomicUsize::new(0),
        reply: Err("provider down".into()),
    };
    let result = understand(
        "u-2".into(),
        &digests,
        &failing,
        UnderstandLimits::default(),
        &RunControl::default(),
        &|_: usize, _: Progress| {},
    )
    .await;
    assert_eq!(failing.calls.load(Ordering::SeqCst), 2);
    assert_eq!(result.details()["fallback"], "scan_only");
}

#[derive(Default)]
struct RecordingApplier {
    calls: Mutex<Vec<Vec<FactRecord>>>,
    outcome: Mutex<Option<ApplyOutcome>>,
}

impl FactApplier for RecordingApplier {
    fn apply(
        &self,
        _session_id: &str,
        _cwd: &Path,
        facts: &[FactRecord],
    ) -> Result<ApplyOutcome, String> {
        self.calls.lock().expect("calls").push(facts.to_vec());
        Ok(self
            .outcome
            .lock()
            .expect("outcome")
            .clone()
            .unwrap_or(ApplyOutcome::Committed {
                sha: "0123456789abcdef0123".into(),
                affected_paths: vec!["notes/facts/2026-12.md".into()],
            }))
    }
}

fn result_text(result: &maho_ext_api::AgentToolResult) -> String {
    match &result.content[0] {
        maho_ext_api::ContentBlock::Text(text) => text.text.clone(),
        _ => panic!("text"),
    }
}

#[test]
fn memory_apply_writes_exactly_the_selection_once() {
    let store = CandidateStore::default();
    let candidate = |id: &str, text: &str| Candidate {
        id: id.into(),
        about: None,
        text: text.into(),
        sessions: vec!["a".into(), "b".into()],
        project: None,
    };
    store.insert("u-1", vec![candidate("c1", "one"), candidate("c2", "two")]);
    let applier = RecordingApplier::default();
    let cwd = Path::new(WORK_ALPHA);
    let call = |params: Value, applier: Option<&dyn FactApplier>| {
        tools::memory_apply(&params, &store, applier, "session", cwd)
    };
    // unknown id, unknown candidate: errors, nothing written
    let unknown = call(
        json!({"understand_id": "nope", "selected": ["c1"]}),
        Some(&applier),
    );
    assert_eq!(unknown.is_error, Some(true));
    let stray = call(
        json!({"understand_id": "u-1", "selected": ["c9"]}),
        Some(&applier),
    );
    assert_eq!(stray.is_error, Some(true));
    assert!(result_text(&stray).contains("c9"));
    // empty selection: success with no_facts
    let empty = call(
        json!({"understand_id": "u-1", "selected": []}),
        Some(&applier),
    );
    assert_eq!(empty.is_error, None);
    assert_eq!(
        empty.details,
        json!({"outcome": "no_facts", "affectedPaths": []})
    );
    // memory off: error, nothing written
    let off = call(json!({"understand_id": "u-1", "selected": ["c1"]}), None);
    assert_eq!(off.is_error, Some(true));
    assert!(applier.calls.lock().expect("calls").is_empty());
    // a non-committed outcome reads "Not written ("
    *applier.outcome.lock().expect("outcome") = Some(ApplyOutcome::NotWritten {
        outcome: "no_facts".into(),
        affected_paths: Vec::new(),
    });
    let skipped = call(
        json!({"understand_id": "u-1", "selected": ["c2"]}),
        Some(&applier),
    );
    assert!(result_text(&skipped).starts_with("Not written ("));
    // committed: the applier got exactly the selection once, the text has the short sha
    *applier.outcome.lock().expect("outcome") = None;
    applier.calls.lock().expect("calls").clear();
    let committed = call(
        json!({"understand_id": "u-1", "selected": ["c2"]}),
        Some(&applier),
    );
    let calls = applier.calls.lock().expect("calls").clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].len(), 1);
    assert_eq!(calls[0][0].text, "two");
    assert!(result_text(&committed).contains("0123456789"));
    assert!(!result_text(&committed).contains("0123456789a"));
    assert_eq!(committed.details["outcome"], "committed");
    // and the understanding is closed afterwards
    assert!(store.get("u-1").is_none());
}

fn extension(agent_dir: &Path, homes: Vec<(Source, PathBuf)>) -> TourExtension {
    TourExtension::new(TourSettings {
        agent_dir: agent_dir.to_path_buf(),
        skills_root: PathBuf::from(SKILLS),
        scan: scan_options(homes),
        probe: ProcessProbe::default(),
        applier: None,
        models: None,
        history: HistorySettings::default(),
        limits: UnderstandLimits::default(),
        log: None,
    })
}

fn registered(extension: &TourExtension, cwd: &Path) -> ExtensionApi {
    let mut api = ExtensionApi::new(
        LoadedExtension::new(
            "<builtin:onboarding>",
            cwd.to_path_buf(),
            SourceInfo::default(),
        ),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    extension.register(&mut api);
    api
}

#[test]
fn registration_failures_go_to_the_session_log() {
    use maho_onboarding::tour::extension::{LOG_EVENT, TourLog};
    let dir = tempfile::tempdir().expect("tmp");
    let records: Arc<Mutex<Vec<(String, Value)>>> = Arc::default();
    let sink = Arc::clone(&records);
    let log: TourLog = Arc::new(
        move |event: &str, record: &serde_json::Map<String, Value>| {
            sink.lock()
                .expect("records")
                .push((event.to_owned(), Value::Object(record.clone())));
        },
    );
    let extension = TourExtension::new(TourSettings {
        agent_dir: dir.path().to_path_buf(),
        skills_root: PathBuf::from(SKILLS),
        scan: scan_options(Vec::new()),
        probe: ProcessProbe::default(),
        applier: None,
        models: None,
        history: HistorySettings::default(),
        limits: UnderstandLimits::default(),
        log: Some(log),
    });
    // given the extension already registered on this api
    let mut api = registered(&extension, dir.path());
    assert!(records.lock().expect("records").is_empty());
    // when it registers again, its RPC handlers are refused as duplicates
    extension.register(&mut api);
    // then each refusal is a session-log record, not a stderr line
    let records = records.lock().expect("records");
    assert!(!records.is_empty());
    for (event, record) in records.iter() {
        assert_eq!(event, LOG_EVENT);
        assert_eq!(record["action"], "register");
        assert!(
            record["error"]
                .as_str()
                .is_some_and(|error| !error.is_empty())
        );
    }
}

#[tokio::test]
async fn registration_exposes_the_tools_flags_and_state_rpcs() {
    let dir = tempfile::tempdir().expect("tmp");
    let extension = extension(dir.path(), Vec::new());
    let api = registered(&extension, dir.path());
    // the three tools are search-exposed in the onboarding group
    for name in [
        tools::SESSION_HISTORY_TOOL,
        tools::UNDERSTAND_TOOL,
        tools::MEMORY_APPLY_TOOL,
    ] {
        let tool = api
            .registered
            .tools
            .iter()
            .find(|tool| tool.definition.name == name)
            .unwrap_or_else(|| panic!("{name} registered"));
        assert_eq!(tool.definition.exposure, Some(ToolExposure::Search));
        assert_eq!(tool.definition.search_group.as_deref(), Some("onboarding"));
        assert_eq!(tool.definition.parameters["additionalProperties"], false);
    }
    // both flags are registered
    let flags: Vec<&str> = api
        .registered
        .flags
        .iter()
        .map(|f| f.name.as_str())
        .collect();
    assert!(flags.contains(&"onboard"));
    assert!(flags.contains(&"omo-senpi-onboarding-disabled"));
    // state RPCs answer the snapshot after their action
    let rpc = |name: &str| api.registered.rpc_handlers[name].clone();
    let empty = rpc("omo.onboarding.state.get")(json!({}))
        .await
        .expect("get");
    assert_eq!(
        empty,
        json!({"completed": false, "completedAt": null, "inProgress": false})
    );
    extension
        .shared()
        .tour
        .before_agent_start(TUI, "prompt", false, "s1", &|| false, &Widget::default())
        .expect("claimed");
    let completed = rpc("omo.onboarding.state.complete")(json!({}))
        .await
        .expect("complete");
    assert_eq!(completed["completed"], true);
    assert!(completed["completedAt"].is_string());
    let reset = rpc("omo.onboarding.state.reset")(json!({}))
        .await
        .expect("reset");
    assert_eq!(
        reset,
        json!({"completed": false, "completedAt": null, "inProgress": false})
    );
    assert!(!extension.shared().tour.has_pending_run());
    assert!(
        !dir.path()
            .join("omo-senpi/omo-native")
            .join(COMPLETION_FILE)
            .exists()
    );
}

fn emitter() -> (Emitter, mpsc::UnboundedReceiver<(String, Value)>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let emit: Emitter = Arc::new(move |name: &str, data: Value| {
        tx.send((name.to_owned(), data)).expect("receiver alive");
    });
    (emit, rx)
}

async fn until_done(rx: &mut mpsc::UnboundedReceiver<(String, Value)>, event: &str) -> Vec<Value> {
    let mut seen = Vec::new();
    loop {
        let (name, data) = tokio::time::timeout(WAIT, rx.recv())
            .await
            .expect("in time")
            .expect("event");
        assert_eq!(name, event);
        let done = data["kind"] == "done";
        seen.push(data);
        if done {
            return seen;
        }
    }
}

#[tokio::test]
async fn the_desktop_scan_streams_events_and_apply_points_at_the_importer() {
    let dir = tempfile::tempdir().expect("tmp");
    let home = tempfile::tempdir().expect("tmp");
    two_sessions(home.path());
    let extension = extension(
        dir.path(),
        vec![(Source::ClaudeAgent, home.path().to_path_buf())],
    );
    let shared = extension.shared();
    let (emit, mut rx) = emitter();
    // when a scan starts, then it answers a scan id and streams to a final done
    let answer = desktop::start_scan(shared, &json!({}), emit);
    let scan_id = answer["scanId"].as_str().expect("scan id").to_owned();
    let events = until_done(&mut rx, desktop::SCAN_EVENT).await;
    assert!(events.iter().all(|event| event["scanId"] == scan_id));
    assert!(events.iter().any(|event| event["source"] == "sessions"
        && event["kind"] == "item"
        && event["item"]["kind"] == "session"));
    assert!(events.iter().any(|event| event["source"] == "projects"
        && event["kind"] == "source_done"
        && event["counts"]["found"] == 1));
    // apply: unknown scan is invalid, an import stage is unavailable, no stage applies nothing
    assert_eq!(
        desktop::apply(shared, &json!({"scanId": "nope", "stages": []}))["kind"],
        "invalid"
    );
    assert_eq!(
        desktop::apply(
            shared,
            &json!({"scanId": scan_id, "stages": ["credentials"]})
        )["kind"],
        "unavailable"
    );
    assert_eq!(
        desktop::apply(shared, &json!({"scanId": scan_id, "stages": []})),
        json!({"scanId": scan_id, "applied": []})
    );
    // understand without consent is invalid
    assert_eq!(
        desktop::start_understand(
            shared,
            &json!({"scanId": scan_id, "model": "a/b"}),
            emitter().0
        )["kind"],
        "invalid"
    );
}

#[tokio::test]
async fn desktop_sessions_tag_each_transcript() {
    let dir = tempfile::tempdir().expect("tmp");
    let home = tempfile::tempdir().expect("tmp");
    two_sessions(home.path());
    let extension = extension(dir.path(), Vec::new());
    let (emit, mut rx) = emitter();
    let request = json!({
        "workspaceRoot": WORK_ALPHA,
        "homes": [{"source": "claudeAgent", "homePath": home.path()}],
        "completed": [{"source": "claudeAgent", "sessionId": "s-one"}],
        "excludedDirectories": [],
        "managedWorktreeDirectories": [],
    });
    // malformed requests are unavailable
    assert_eq!(
        desktop::start_sessions(extension.shared(), &json!({"homes": []}), emitter().0)["kind"],
        "unavailable"
    );
    // when sessions are listed, then each transcript gets one tagged outcome, then done
    let answer = desktop::start_sessions(extension.shared(), &request, emit);
    let scan_id = answer["scanId"].as_str().expect("scan id").to_owned();
    let events = until_done(&mut rx, desktop::SESSIONS_EVENT).await;
    let tags: HashMap<String, String> = events
        .iter()
        .filter(|event| event["kind"] == "outcome")
        .map(|event| {
            assert_eq!(event["scanId"], scan_id);
            (
                event["outcome"]["sessionId"]
                    .as_str()
                    .expect("id")
                    .to_owned(),
                event["outcome"]["_tag"].as_str().expect("tag").to_owned(),
            )
        })
        .collect();
    assert_eq!(
        tags.get("s-one").map(String::as_str),
        Some("AlreadyImported")
    );
    assert_eq!(tags.get("s-two").map(String::as_str), Some("Importable"));

    // projects answers the project list with the imported id
    let projects = desktop::projects(
        Arc::clone(extension.shared()),
        json!({
            "homes": [{"source": "claudeAgent", "homePath": home.path()}],
            "importedProjects": [{"id": "p1", "workspaceRoot": WORK_ALPHA}],
            "excludedDirectories": [],
            "managedWorktreeDirectories": [],
        }),
    )
    .await;
    assert_eq!(projects["projects"][0]["workspaceRoot"], WORK_ALPHA);
    assert_eq!(projects["projects"][0]["importedProjectId"], "p1");
}
