//! Tests written from docs/cleanroom/specs/tool-integrations.md §9.7 (thread tools, stages A-C),
//! using two in-process sessions on a temporary gateway root.

use maho_ext_api::ChildPermissions;
use maho_gateway::control::{ControlHost, ReasoningScope, apply_controls};
use maho_gateway::store::TurnState;
use maho_gateway::threads::{
    self, LaunchSpec, Launched, SessionLauncher, ThreadCaller, ThreadEnv, finish_boot, take_boot,
};
use maho_gateway::tools::ToolOutcome;
use maho_gateway::{Endpoint, Mode, Sender, Store};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

const BOUND: Duration = Duration::from_secs(10);
const CALLER: &str = "aaaa1111";
const TARGET: &str = "bbbb2222";

struct Fixture {
    _dir: tempfile::TempDir,
    store: Store,
    cwd: PathBuf,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let cwd = dir.path().join("work");
    std::fs::create_dir_all(&cwd).expect("cwd");
    let store = Store::new(dir.path().join("gw"));
    Fixture {
        _dir: dir,
        store,
        cwd,
    }
}

fn register(fx: &Fixture, id: &str, session_file: Option<&Path>, running: bool) {
    fx.store
        .register(&Endpoint {
            version: 1,
            session_id: id.into(),
            name: None,
            cwd: fx.cwd.to_string_lossy().into_owned(),
            pid: std::process::id(),
            started_at: maho_gateway::store::now(),
            session_file: session_file.map(|path| path.to_string_lossy().into_owned()),
            turn: Some(TurnState {
                id: format!("turn-{id}"),
                running,
            }),
            ..Endpoint::default()
        })
        .expect("register");
}

fn env(fx: &Fixture, id: &str) -> ThreadEnv {
    ThreadEnv::new(
        fx.store.clone(),
        ThreadCaller {
            session_id: id.into(),
            name: None,
            cwd: fx.cwd.clone(),
            hop: 0,
            can_launch: true,
            permissions: ChildPermissions::default(),
        },
        3,
    )
}

async fn call(env: &ThreadEnv, tool: &str, params: Value) -> ToolOutcome {
    tokio::time::timeout(BOUND, threads::run(env, tool, &params))
        .await
        .expect("tool finished")
}

fn code(outcome: &ToolOutcome) -> &str {
    assert!(outcome.is_error, "expected an error: {}", outcome.text);
    outcome.details["code"].as_str().unwrap_or_default()
}

fn ok(outcome: &ToolOutcome) -> &Value {
    assert!(!outcome.is_error, "unexpected error: {}", outcome.text);
    &outcome.details
}

/// A control-record target that records what it was asked to do.
#[derive(Default)]
struct FakeHost {
    running: Option<String>,
    model: Mutex<Option<String>>,
    renamed: Mutex<Option<String>>,
    closed: Mutex<bool>,
    /// Background jobs of the running turn; emptied by `stop_turn_jobs`.
    turn_jobs: Mutex<Vec<maho_ext_api::BackgroundJob>>,
}

impl ControlHost for FakeHost {
    fn is_idle(&self) -> bool {
        self.running.is_none()
    }
    fn running_turn(&self) -> Option<String> {
        self.running.clone()
    }
    fn interrupt(&self) -> Result<(), String> {
        Ok(())
    }
    fn stop_turn_jobs(&self) -> Vec<maho_ext_api::BackgroundJob> {
        std::mem::take(&mut *self.turn_jobs.lock().expect("turn jobs lock"))
    }
    fn close(&self) -> Result<(), String> {
        *self.closed.lock().expect("closed flag lock") = true;
        Ok(())
    }
    fn set_model(&self, model: &str, _provider: Option<&str>) -> Result<String, String> {
        let applied = format!("prov/{model}");
        *self.model.lock().expect("model lock") = Some(applied.clone());
        Ok(applied)
    }
    fn set_reasoning(&self, _level: &str, _scope: ReasoningScope) -> Result<(), String> {
        Ok(())
    }
    fn rename(&self, name: &str) -> Result<(), String> {
        *self.renamed.lock().expect("renamed lock") = Some(name.into());
        Ok(())
    }
}

/// Runs `tool` while the target applies the control record it queues, awaiting the queue event.
async fn call_with_target(
    mut env: ThreadEnv,
    tool: &str,
    params: Value,
    store: &Store,
    host: &FakeHost,
) -> ToolOutcome {
    let (queued, mut events) = mpsc::unbounded_channel::<String>();
    env.on_control = Some(Arc::new(
        move |target: &str, _record: &maho_gateway::control::ControlRecord| {
            let _ = queued.send(target.to_owned());
        },
    ));
    let target_side = async {
        let target = events.recv().await.expect("a control record was queued");
        apply_controls(store, &target, host);
    };
    let (outcome, ()) = tokio::time::timeout(BOUND, async {
        tokio::join!(threads::run(&env, tool, &params), target_side)
    })
    .await
    .expect("tool finished");
    outcome
}

fn session_line(role: &str, text: &str) -> String {
    format!(
        "{}\n",
        json!({"type": "message", "message": {"role": role, "content": [{"type": "text", "text": text}]}})
    )
}

fn append(path: &Path, text: &str) {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .expect("open session file");
    file.write_all(text.as_bytes()).expect("append");
}

#[tokio::test]
async fn a1_list_marks_the_caller_and_hides_archived_sessions() {
    // given two sessions in the same workspace
    let fx = fixture();
    register(&fx, CALLER, None, false);
    register(&fx, TARGET, None, true);
    let caller = env(&fx, CALLER);
    // when the caller lists them
    let listed = call(&caller, "thread_list", json!({})).await;
    // then both appear and only the caller is `self`
    let rows = ok(&listed)["threads"].as_array().unwrap().clone();
    assert_eq!(rows.len(), 2);
    let me = rows.iter().find(|row| row["thread"] == CALLER).unwrap();
    let other = rows.iter().find(|row| row["thread"] == TARGET).unwrap();
    assert_eq!(me["self"], true);
    assert_eq!(other["self"], false);
    assert_eq!(other["status"], "running");

    ok(&call(&caller, "thread_archive", json!({"thread": TARGET})).await);
    let listed = call(&caller, "thread_list", json!({})).await;
    assert_eq!(ok(&listed)["threads"].as_array().unwrap().len(), 1);
    let archived = call(&caller, "thread_list", json!({"state": ["archived"]})).await;
    let rows = ok(&archived)["threads"].as_array().unwrap().clone();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["thread"], TARGET);
    assert_eq!(rows[0]["status"], "archived");
}

#[tokio::test]
async fn a2_read_tails_then_follows_the_cursor_and_wakes_on_new_output() {
    let fx = fixture();
    let file = fx.cwd.join("target.jsonl");
    append(
        &file,
        &format!(
            "{}\n{}",
            json!({"type": "session", "id": TARGET}),
            session_line("user", "hello")
        ),
    );
    register(&fx, CALLER, None, false);
    register(&fx, TARGET, Some(&file), true);
    let caller = env(&fx, CALLER);

    let first = call(&caller, "thread_read", json!({"thread": TARGET})).await;
    let details = ok(&first).clone();
    assert!(details["text"].as_str().unwrap().contains("user: hello"));
    let cursor = details["cursor"].as_str().unwrap().to_owned();

    append(&file, &session_line("assistant", "done"));
    let second = call(
        &caller,
        "thread_read",
        json!({"thread": TARGET, "cursor": cursor}),
    )
    .await;
    let details = ok(&second).clone();
    assert_eq!(details["text"], "assistant: done");
    assert_eq!(details["latest_output"], "done");
    let cursor = details["cursor"].as_str().unwrap().to_owned();

    let params = json!({"thread": TARGET, "cursor": cursor, "wait_ms": 600_000});
    let started = std::time::Instant::now();
    let (third, ()) = tokio::time::timeout(BOUND, async {
        tokio::join!(threads::run(&caller, "thread_read", &params), async {
            append(&file, &session_line("assistant", "more"));
        })
    })
    .await
    .expect("read woke up");
    assert_eq!(ok(&third)["text"], "assistant: more");
    assert!(started.elapsed() < BOUND);
}

#[tokio::test]
async fn a3_auto_send_steers_a_running_target_and_checks_the_turn() {
    let fx = fixture();
    register(&fx, CALLER, None, false);
    register(&fx, TARGET, None, true);
    let caller = env(&fx, CALLER);

    let sent = call(
        &caller,
        "thread_send",
        json!({"thread": TARGET, "message": "status?"}),
    )
    .await;
    assert_eq!(ok(&sent)["delivered_as"], "steer");
    let pending = fx.store.pending(TARGET);
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].1.deliver_as, Mode::Steer);

    let mismatch = call(
        &caller,
        "thread_send",
        json!({"thread": TARGET, "message": "again", "expected_turn_id": "turn-other"}),
    )
    .await;
    assert_eq!(code(&mismatch), "turn_mismatch");
    assert_eq!(fx.store.pending(TARGET).len(), 1);
}

#[tokio::test]
async fn a4_close_refuses_unread_messages_unless_forced() {
    let fx = fixture();
    register(&fx, CALLER, None, false);
    register(&fx, TARGET, None, false);
    let caller = env(&fx, CALLER);
    let sent = call(
        &caller,
        "thread_send",
        json!({"thread": TARGET, "message": "read me"}),
    )
    .await;
    let delivery_id = ok(&sent)["delivery_id"].clone();

    let refused = call(&caller, "thread_close", json!({"thread": TARGET})).await;
    assert_eq!(code(&refused), "unread_messages");
    assert_eq!(refused.details["deliveries"], json!([delivery_id]));

    let host = FakeHost::default();
    let closed = call_with_target(
        caller,
        "thread_close",
        json!({"thread": TARGET, "force": true}),
        &fx.store,
        &host,
    )
    .await;
    let details = ok(&closed);
    assert_eq!(details["closed"], true);
    assert_eq!(details["dropped_deliveries"], json!([delivery_id]));
    assert!(*host.closed.lock().unwrap());
    assert!(fx.store.pending(TARGET).is_empty());
}

#[tokio::test]
async fn a5_rename_self_updates_the_record_and_rejects_bad_aliases() {
    let fx = fixture();
    register(&fx, CALLER, None, false);
    let caller = env(&fx, CALLER);
    let host = FakeHost::default();
    let renamed = call_with_target(
        caller.clone(),
        "thread_rename",
        json!({"name": "planner"}),
        &fx.store,
        &host,
    )
    .await;
    assert_eq!(ok(&renamed)["name"], "planner");
    assert_eq!(host.renamed.lock().unwrap().as_deref(), Some("planner"));
    let record = fx
        .store
        .endpoints()
        .into_iter()
        .find(|endpoint| endpoint.session_id == CALLER)
        .unwrap();
    assert_eq!(record.name.as_deref(), Some("planner"));

    let bad = call(&caller, "thread_rename", json!({"alias": "bad alias"})).await;
    assert_eq!(code(&bad), "invalid_arguments");
}

#[tokio::test]
async fn a6_set_model_on_an_idle_target_applies() {
    let fx = fixture();
    register(&fx, CALLER, None, false);
    register(&fx, TARGET, None, false);
    let host = FakeHost::default();
    let changed = call_with_target(
        env(&fx, CALLER),
        "thread_set_model",
        json!({"thread": TARGET, "model": "model-x"}),
        &fx.store,
        &host,
    )
    .await;
    let details = ok(&changed);
    assert_eq!(details["applied"], true);
    assert_eq!(details["model"], "prov/model-x");
    assert_eq!(host.model.lock().unwrap().as_deref(), Some("prov/model-x"));
    let record = fx
        .store
        .endpoints()
        .into_iter()
        .find(|endpoint| endpoint.session_id == TARGET)
        .unwrap();
    assert_eq!(record.model.as_deref(), Some("prov/model-x"));
}

#[test]
fn model_changes_wait_for_an_idle_target() {
    let fx = fixture();
    register(&fx, TARGET, None, true);
    let record = maho_gateway::control::ControlRecord::new(
        CALLER,
        maho_gateway::control::ControlAction::SetModel {
            model: "model-x".into(),
            provider: None,
        },
    );
    fx.store.send_control(TARGET, &record).unwrap();
    let busy = FakeHost {
        running: Some("turn-1".into()),
        ..FakeHost::default()
    };
    assert_eq!(apply_controls(&fx.store, TARGET, &busy), 0);
    assert_eq!(fx.store.pending_controls(TARGET).len(), 1);
    let idle = FakeHost::default();
    assert_eq!(apply_controls(&fx.store, TARGET, &idle), 1);
    assert!(fx.store.take_reply(&record.id).unwrap().applied);
}

#[tokio::test]
async fn a7_a_repeated_idempotency_key_delivers_once() {
    let fx = fixture();
    register(&fx, CALLER, None, false);
    register(&fx, TARGET, None, false);
    let caller = env(&fx, CALLER);
    let params = json!({"thread": TARGET, "message": "once", "idempotency_key": "k-1"});
    let first = call(&caller, "thread_send", params.clone()).await;
    let second = call(&caller, "thread_send", params).await;
    assert_eq!(ok(&first)["delivery_id"], ok(&second)["delivery_id"]);
    assert_eq!(fx.store.pending(TARGET).len(), 1);
}

#[tokio::test]
async fn given_a_call_still_running_with_a_key_when_the_same_key_arrives_then_it_does_not_act_again()
 {
    let fx = fixture();
    register(&fx, CALLER, None, false);
    register(&fx, TARGET, None, true);
    let (queued, mut events) = mpsc::unbounded_channel::<String>();
    let mut first_env = env(&fx, CALLER);
    first_env.on_control = Some(Arc::new(
        move |target: &str, _record: &maho_gateway::control::ControlRecord| {
            let _ = queued.send(target.to_owned());
        },
    ));
    let second_env = env(&fx, CALLER);
    let params = json!({"thread": TARGET, "idempotency_key": "k-interrupt"});
    let host = FakeHost {
        running: Some(format!("turn-{TARGET}")),
        ..FakeHost::default()
    };
    let other_side = async {
        let target = events
            .recv()
            .await
            .expect("the first call queued its request");
        let second = threads::run(&second_env, "thread_interrupt", &params).await;
        assert_eq!(fx.store.pending_controls(&target).len(), 1);
        apply_controls(&fx.store, &target, &host);
        second
    };
    let (first, second) = tokio::time::timeout(BOUND, async {
        tokio::join!(
            threads::run(&first_env, "thread_interrupt", &params),
            other_side
        )
    })
    .await
    .expect("both calls finished");
    assert_eq!(ok(&first)["interrupted"], true);
    assert_eq!(code(&second), "in_progress");
    let replayed = call(&second_env, "thread_interrupt", params.clone()).await;
    assert_eq!(ok(&replayed)["interrupted"], true);
    assert!(fx.store.pending_controls(TARGET).is_empty());
}

#[tokio::test]
async fn given_a_ledger_record_older_than_the_window_when_a_keyed_call_runs_then_it_is_removed() {
    let fx = fixture();
    register(&fx, CALLER, None, false);
    register(&fx, TARGET, None, false);
    let ledger = fx.store.root().join("ledger").join(CALLER);
    std::fs::create_dir_all(&ledger).expect("ledger dir");
    let stale = ledger.join("thread_send-0000000000000000.json");
    let file = std::fs::File::create(&stale).expect("stale record");
    file.set_modified(std::time::SystemTime::now() - Duration::from_secs(11 * 60))
        .expect("age the record");
    drop(file);
    let params = json!({"thread": TARGET, "message": "hi", "idempotency_key": "k-2"});
    ok(&call(&env(&fx, CALLER), "thread_send", params).await);
    assert!(!stale.exists());
}

#[test]
fn given_reports_and_acks_racing_on_one_outbox_then_no_row_is_lost() {
    let fx = fixture();
    register(&fx, CALLER, None, false);
    let runtime = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime")
    };
    let bound = runtime().block_on(call(
        &env(&fx, CALLER),
        "thread_bind",
        json!({"platform": "slack", "account_id": "T1", "chat_id": "C1"}),
    ));
    let binding = ok(&bound)["binding_id"].as_str().unwrap().to_owned();
    let reporters = 6;
    let reports = 10;
    std::thread::scope(|scope| {
        for _ in 0..reporters {
            scope.spawn(|| {
                let runtime = runtime();
                let caller = env(&fx, CALLER);
                for _ in 0..reports {
                    ok(&runtime.block_on(call(
                        &caller,
                        "thread_report",
                        json!({"kind": "report", "text": "progress"}),
                    )));
                }
            });
        }
        scope.spawn(|| {
            let runtime = runtime();
            let connector = env(&fx, CALLER);
            for cursor in 1..=reports {
                ok(&runtime.block_on(call(
                    &connector,
                    "thread_outbox_ack",
                    json!({"binding_id": binding, "cursor": cursor}),
                )));
            }
        });
    });
    let outbox = std::fs::read_to_string(
        fx.store
            .root()
            .join("outbox")
            .join(format!("{binding}.jsonl")),
    )
    .expect("outbox");
    let cursors: Vec<u64> = outbox
        .lines()
        .map(|line| {
            serde_json::from_str::<Value>(line).expect("row")["cursor"]
                .as_u64()
                .unwrap()
        })
        .collect();
    let expected: Vec<u64> = (1..=u64::try_from(reporters * reports).unwrap()).collect();
    assert_eq!(cursors, expected);
}

#[test]
fn given_two_answers_racing_for_one_question_then_one_is_delivered() {
    let fx = fixture();
    register(&fx, CALLER, None, false);
    let runtime = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime")
    };
    let caller = env(&fx, CALLER);
    let bound = runtime().block_on(call(
        &caller,
        "thread_bind",
        json!({"platform": "slack", "account_id": "T1", "chat_id": "C1"}),
    ));
    let binding = ok(&bound)["binding_id"].as_str().unwrap().to_owned();
    let asked = runtime().block_on(call(
        &caller,
        "thread_report",
        json!({"kind": "question", "text": "ship it?"}),
    ));
    let token = ok(&asked)["reply_token"].as_str().unwrap().to_owned();
    let answers: Vec<ToolOutcome> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    runtime().block_on(call(
                        &env(&fx, CALLER),
                        "thread_answer",
                        json!({"binding_id": binding, "reply_token": token, "answer": "yes"}),
                    ))
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("answer thread"))
            .collect()
    });
    assert_eq!(answers.iter().filter(|answer| !answer.is_error).count(), 1);
    assert_eq!(fx.store.pending(CALLER).len(), 1);
}

#[test]
fn given_an_entry_longer_than_max_bytes_when_reading_on_then_it_is_skipped_whole() {
    let fx = fixture();
    let file = fx.cwd.join("long.jsonl");
    let long = session_line("user", &"x".repeat(4096));
    append(&file, &session_line("user", "first"));
    append(&file, &long);
    append(&file, &session_line("assistant", "after"));
    let first = threads::read_transcript(&file, Some(0), 200).expect("read");
    assert_eq!(first.text, "user: first");
    let skipped = threads::read_transcript(&file, Some(first.cursor), 200).expect("read");
    assert!(skipped.truncated);
    assert!(skipped.text.contains("skipped"), "{}", skipped.text);
    assert_eq!(skipped.cursor, first.cursor + long.len() as u64);
    let next = threads::read_transcript(&file, Some(skipped.cursor), 200).expect("read");
    assert_eq!(next.text, "assistant: after");
}

#[tokio::test]
async fn given_a_running_turn_with_background_jobs_when_interrupted_then_they_are_stopped_and_reported()
 {
    let fx = fixture();
    register(&fx, CALLER, None, false);
    register(&fx, TARGET, None, true);
    let host = FakeHost {
        running: Some(format!("turn-{TARGET}")),
        turn_jobs: Mutex::new(vec![maho_ext_api::BackgroundJob {
            id: "explore-1".into(),
            description: "Look for callers".into(),
            started_at_ms: 1,
        }]),
        ..FakeHost::default()
    };
    let interrupted = call_with_target(
        env(&fx, CALLER),
        "thread_interrupt",
        json!({"thread": TARGET}),
        &fx.store,
        &host,
    )
    .await;
    let details = ok(&interrupted);
    assert_eq!(details["interrupted"], true);
    assert_eq!(
        details["background"],
        json!([{"id": "explore-1", "description": "Look for callers"}])
    );
    assert!(host.turn_jobs.lock().expect("turn jobs lock").is_empty());
}

/// Simulates a launched session: it takes its boot record, registers and reports back.
#[derive(Debug)]
struct FakeLauncher {
    store: Store,
    session_id: String,
    session_file: PathBuf,
    launched: Mutex<Vec<LaunchSpec>>,
}

impl SessionLauncher for FakeLauncher {
    fn launch(&self, spec: &LaunchSpec) -> Result<Launched, String> {
        self.launched
            .lock()
            .expect("launched lock")
            .push(spec.clone());
        let boot = take_boot(&self.store, &spec.boot).ok_or("no boot record")?;
        if let Some(message) = &boot.message {
            append(&self.session_file, &session_line("user", message));
        }
        self.store
            .register(&Endpoint {
                version: 1,
                session_id: self.session_id.clone(),
                name: boot.name.clone(),
                cwd: spec.cwd.to_string_lossy().into_owned(),
                pid: std::process::id(),
                started_at: maho_gateway::store::now(),
                alias: boot.alias.clone(),
                session_file: Some(self.session_file.to_string_lossy().into_owned()),
                ..Endpoint::default()
            })
            .map_err(|error| error.to_string())?;
        finish_boot(&self.store, &spec.boot, &self.session_id)
            .map_err(|error| error.to_string())?;
        Ok(Launched {
            pane: None,
            abort: Box::new(|| Ok(())),
        })
    }
}

/// Starts a process that never registers; records whether it was stopped again.
#[derive(Debug, Default)]
struct SilentLauncher {
    stopped: Arc<std::sync::atomic::AtomicBool>,
}

impl SessionLauncher for SilentLauncher {
    fn launch(&self, _spec: &LaunchSpec) -> Result<Launched, String> {
        let stopped = Arc::clone(&self.stopped);
        Ok(Launched {
            pane: None,
            abort: Box::new(move || {
                stopped.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }),
        })
    }
}

#[tokio::test]
async fn given_a_session_that_never_registers_when_create_gives_up_then_the_process_is_stopped() {
    let fx = fixture();
    register(&fx, CALLER, None, false);
    let launcher = Arc::new(SilentLauncher::default());
    let mut caller = env(&fx, CALLER);
    caller.launcher = Some(launcher.clone());
    caller.boot_wait = Duration::from_millis(50);
    let created = call(&caller, "thread_create", json!({"message": "hi"})).await;
    assert_eq!(code(&created), "io");
    assert!(launcher.stopped.load(std::sync::atomic::Ordering::SeqCst));
    assert!(
        !fx.store
            .root()
            .join("boot")
            .read_dir()
            .is_ok_and(|mut entries| entries.next().is_some())
    );
}

#[tokio::test]
async fn b1_create_starts_a_session_with_the_message_as_its_first_prompt() {
    let fx = fixture();
    register(&fx, CALLER, None, false);
    let launcher = Arc::new(FakeLauncher {
        store: fx.store.clone(),
        session_id: "cccc3333".into(),
        session_file: fx.cwd.join("new.jsonl"),
        launched: Mutex::new(Vec::new()),
    });
    let mut caller = env(&fx, CALLER);
    caller.launcher = Some(launcher.clone());

    let created = call(
        &caller,
        "thread_create",
        json!({"message": "start here", "name": "worker", "alias": "w-1"}),
    )
    .await;
    let details = ok(&created);
    assert_eq!(details["thread"], "cccc3333");
    assert_eq!(launcher.launched.lock().unwrap()[0].session_file, None);

    let listed = call(&caller, "thread_list", json!({})).await;
    let rows = ok(&listed)["threads"].as_array().unwrap().clone();
    let new = rows.iter().find(|row| row["thread"] == "cccc3333").unwrap();
    assert_eq!(new["name"], "worker");
    assert_eq!(new["alias"], "w-1");
    let read = call(&caller, "thread_read", json!({"thread": "w-1"})).await;
    assert!(
        ok(&read)["text"]
            .as_str()
            .unwrap()
            .starts_with("user: start here")
    );

    let mut child = env(&fx, CALLER);
    child.caller.can_launch = false;
    let refused = call(&child, "thread_create", json!({})).await;
    assert_eq!(code(&refused), "unsupported");
}

#[tokio::test]
async fn b2_handoff_to_an_inactive_session_reopens_it() {
    let fx = fixture();
    register(&fx, CALLER, None, false);
    let file = fx.cwd.join("old.jsonl");
    append(&file, &session_line("user", "earlier work"));
    register(&fx, "dddd4444", Some(&file), false);
    fx.store.unregister("dddd4444");
    let launcher = Arc::new(FakeLauncher {
        store: fx.store.clone(),
        session_id: "dddd4444".into(),
        session_file: file.clone(),
        launched: Mutex::new(Vec::new()),
    });
    let mut caller = env(&fx, CALLER);
    caller.launcher = Some(launcher.clone());

    let listed = call(&caller, "thread_list", json!({})).await;
    let rows = ok(&listed)["threads"].as_array().unwrap().clone();
    let old = rows.iter().find(|row| row["thread"] == "dddd4444").unwrap();
    assert_eq!(old["status"], "inactive");

    let handed = call(
        &caller,
        "thread_handoff",
        json!({"thread": "dddd4444", "message": "continue the migration"}),
    )
    .await;
    let details = ok(&handed);
    assert_eq!(details["reopened"], true);
    assert_eq!(details["thread"], "dddd4444");
    assert_eq!(
        launcher.launched.lock().unwrap()[0].session_file.as_deref(),
        Some(file.as_path())
    );
    let reread = call(&caller, "thread_read", json!({"thread": "dddd4444"})).await;
    assert!(
        ok(&reread)["text"]
            .as_str()
            .unwrap()
            .contains("user: continue the migration")
    );
}

#[tokio::test]
async fn given_a_caller_permission_mode_when_a_session_is_started_then_the_launch_carries_it() {
    let fx = fixture();
    register(&fx, CALLER, None, false);
    let launcher = Arc::new(FakeLauncher {
        store: fx.store.clone(),
        session_id: "eeee5555".into(),
        session_file: fx.cwd.join("new.jsonl"),
        launched: Mutex::new(Vec::new()),
    });
    let permissions = ChildPermissions {
        preset: Some("read-only".into()),
        rules: Some("bash=deny".into()),
        exclude_tools: vec!["computer".into(), "bash".into()],
        ..ChildPermissions::default()
    };
    let mut caller = env(&fx, CALLER);
    caller.caller.permissions = permissions.clone();
    caller.launcher = Some(launcher.clone());

    let created = call(&caller, "thread_create", json!({"message": "hi"})).await;
    assert_eq!(ok(&created)["thread"], "eeee5555");
    assert_eq!(
        launcher.launched.lock().unwrap()[0].permissions,
        permissions
    );
}

#[tokio::test]
async fn c1_relay_question_round_trip() {
    let fx = fixture();
    register(&fx, CALLER, None, false);
    let caller = env(&fx, CALLER);

    let bound = call(
        &caller,
        "thread_bind",
        json!({"platform": "slack", "account_id": "T1", "chat_id": "C1"}),
    )
    .await;
    let binding = ok(&bound)["binding_id"].as_str().unwrap().to_owned();
    let again = call(
        &caller,
        "thread_bind",
        json!({"platform": "slack", "account_id": "T1", "chat_id": "C1"}),
    )
    .await;
    assert_eq!(ok(&again)["binding_id"], binding.as_str());

    let reported = call(
        &caller,
        "thread_report",
        json!({"kind": "question", "text": "ship it?"}),
    )
    .await;
    let token = ok(&reported)["reply_token"].as_str().unwrap().to_owned();
    assert_eq!(ok(&reported)["cursor"], 1);

    let outbox = call(&caller, "thread_outbox", json!({"binding_id": binding})).await;
    let rows = ok(&outbox)["rows"].as_array().unwrap().clone();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["reply_token"], token.as_str());
    assert_eq!(ok(&outbox)["next_cursor"], 1);

    let answered = call(
        &caller,
        "thread_answer",
        json!({"binding_id": binding, "reply_token": token, "answer": "yes"}),
    )
    .await;
    ok(&answered);
    let pending = fx.store.pending(CALLER);
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].1.text, "yes");
    assert_eq!(
        pending[0].1.sender,
        Sender::Connector {
            platform: "slack".into()
        }
    );

    let reused = call(
        &caller,
        "thread_answer",
        json!({"binding_id": binding, "reply_token": token, "answer": "no"}),
    )
    .await;
    assert_eq!(code(&reused), "not_found");

    ok(&call(
        &caller,
        "thread_outbox_ack",
        json!({"binding_id": binding, "cursor": 1, "provider_message_id": "m-1"}),
    )
    .await);
    let drained = call(&caller, "thread_outbox", json!({"binding_id": binding})).await;
    assert!(ok(&drained)["rows"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn unknown_targets_and_inactive_sessions_report_their_codes() {
    let fx = fixture();
    register(&fx, CALLER, None, false);
    register(&fx, "eeee5555", None, false);
    fx.store.unregister("eeee5555");
    let caller = env(&fx, CALLER);
    let missing = call(
        &caller,
        "thread_send",
        json!({"thread": "zzzz9999", "message": "hi"}),
    )
    .await;
    assert_eq!(code(&missing), "not_found");
    let inactive = call(
        &caller,
        "thread_send",
        json!({"thread": "eeee5555", "message": "hi"}),
    )
    .await;
    assert_eq!(code(&inactive), "not_live");
    let to_self = call(
        &caller,
        "thread_send",
        json!({"thread": CALLER, "message": "hi"}),
    )
    .await;
    assert_eq!(code(&to_self), "self_target");
}
