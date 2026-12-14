//! Delivery of background results (docs/cleanroom/specs/task-integration.md §4 steer delivery,
//! §5 results that settled while the parent was closed, §6 session hold). Every wait is on an
//! exact signal (a sent message, a settle callback, a reaped child) with a bounded timeout.
use maho_ext_api::{
    CustomMessage, DeliverAs, ExtensionActions, ExtensionApi, ExtensionFailure, ExtensionRuntime,
    ExtensionSessionProfile, LoadedExtension, MessageDeliveryReceipt, SendMessageOptions,
    SendUserMessageOptions, ToolContent, ToolInfo, UserMessageContent,
};
use maho_task::runner::{BoxFuture, CancelToken, RunOutcome, RunSpec, TaskRunner};
use maho_task::{
    ModelChoice, SpawnRequest, StateDir, TaskManager, TaskManagerOptions, TaskRecord, TaskSettings,
    TaskStatus, bind_settled_batcher, bundled_agents,
};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Semaphore, mpsc};

const LIMIT: Duration = Duration::from_secs(10);
const SESSION: &str = "parent-session";

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Records every message with its options; receipts are settled by the test (`manual`) or at once.
struct Sink {
    sent: Mutex<Vec<(CustomMessage, SendMessageOptions)>>,
    receipts: Mutex<Vec<MessageDeliveryReceipt>>,
    signal: mpsc::UnboundedSender<()>,
    manual: bool,
}

impl Sink {
    fn new(manual: bool) -> (Arc<Self>, mpsc::UnboundedReceiver<()>) {
        let (signal, rx) = mpsc::unbounded_channel();
        let sink = Self {
            sent: Mutex::default(),
            receipts: Mutex::default(),
            signal,
            manual,
        };
        (Arc::new(sink), rx)
    }

    fn texts(&self) -> Vec<String> {
        lock(&self.sent)
            .iter()
            .map(|(message, _)| match &message.content[0] {
                ToolContent::Text { text, .. } => text.clone(),
                _ => String::new(),
            })
            .collect()
    }
}

impl ExtensionActions for Sink {
    fn send_message(
        &self,
        message: CustomMessage,
        options: SendMessageOptions,
    ) -> Result<(), ExtensionFailure> {
        lock(&self.sent).push((message, options));
        let _ = self.signal.send(());
        Ok(())
    }
    fn send_message_with_receipt(
        &self,
        message: CustomMessage,
        options: SendMessageOptions,
    ) -> Result<MessageDeliveryReceipt, ExtensionFailure> {
        let receipt = if self.manual {
            MessageDeliveryReceipt::pending()
        } else {
            MessageDeliveryReceipt::delivered()
        };
        lock(&self.receipts).push(receipt.clone());
        self.send_message(message, options)?;
        Ok(receipt)
    }
    fn send_user_message(
        &self,
        _: UserMessageContent,
        _: SendUserMessageOptions,
    ) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn append_entry(&self, _: &str, _: Option<serde_json::Value>) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn get_all_tools(&self) -> Result<Vec<ToolInfo>, ExtensionFailure> {
        Ok(Vec::new())
    }
}

fn api(sink: &Arc<Sink>) -> Arc<ExtensionApi> {
    let runtime = ExtensionRuntime::default();
    runtime.bind(Arc::clone(sink) as Arc<dyn ExtensionActions>);
    Arc::new(ExtensionApi::new(
        LoadedExtension::new("task", "/tmp".into(), Default::default()),
        ExtensionSessionProfile::default(),
        Default::default(),
        runtime,
    ))
}

/// Runs whose prompt contains `hold` wait for a `gate` permit; every run signals `started`.
struct GateRunner {
    gate: Semaphore,
    started: Semaphore,
}

impl Default for GateRunner {
    fn default() -> Self {
        Self {
            gate: Semaphore::new(0),
            started: Semaphore::new(0),
        }
    }
}

impl TaskRunner for GateRunner {
    fn run<'a>(
        &'a self,
        spec: &'a RunSpec,
        cancel: CancelToken,
        on_start: Box<dyn FnOnce(Option<u32>) + Send + 'a>,
    ) -> BoxFuture<'a, RunOutcome> {
        Box::pin(async move {
            on_start(None);
            self.started.add_permits(1);
            if spec.prompt.contains("hold") {
                tokio::select! {
                    permit = self.gate.acquire() => {
                        if let Ok(permit) = permit {
                            permit.forget();
                        }
                    }
                    () = cancel.cancelled() => {
                        return RunOutcome { cancelled: true, ..RunOutcome::default() };
                    }
                }
            }
            let _ = std::fs::write(&spec.output_path, format!("done {}", spec.task_id));
            RunOutcome {
                exit_code: Some(0),
                ..RunOutcome::default()
            }
        })
    }
}

fn manager(dir: &Path, runner: &Arc<GateRunner>, settings: TaskSettings) -> Arc<TaskManager> {
    TaskManager::new(TaskManagerOptions {
        state: StateDir::new(dir.join("state")),
        settings,
        runner: Arc::clone(runner) as Arc<dyn TaskRunner>,
        isolation: None,
        observers: Vec::new(),
        hooks: maho_lsp::hooks::HookChain::default(),
        depth: 0,
    })
}

fn background(dir: &Path, name: &str, task: &str) -> SpawnRequest {
    SpawnRequest {
        agent: bundled_agents().remove(0),
        task: task.to_owned(),
        context: None,
        name: Some(name.to_owned()),
        choice: ModelChoice::default(),
        cwd: dir.to_path_buf(),
        background: true,
        isolated: false,
        group: None,
        pane: None,
        quiet: false,
        owner_session: Some(SESSION.to_owned()),
        root_session: Some(SESSION.to_owned()),
        owner_kind: None,
        options: Default::default(),
    }
}

/// A record left on disk by an ended process of `SESSION`.
fn left_behind(id: &str, status: &str, pid: Option<u32>) -> TaskRecord {
    serde_json::from_value(serde_json::json!({
        "id": id, "agent": "task", "description": "left behind", "status": status,
        "model_source": "parent", "session_id": format!("{id}-child"), "cwd": "/",
        "background": true, "pid": pid, "exit_code": null, "error": null, "runs": 1,
        "started_at_ms": 1, "finished_at_ms": null, "owner_session": SESSION
    }))
    .expect("record")
}

async fn next_message(rx: &mut mpsc::UnboundedReceiver<()>) {
    tokio::time::timeout(LIMIT, rx.recv())
        .await
        .expect("a message within the limit")
        .expect("sink open");
}

/// §4 tests 1-2: a settled background result is a steer that triggers a turn, so a parent that
/// is mid-turn sees it at its next tool boundary and an idle parent starts a turn with it.
#[tokio::test]
async fn background_results_are_steered_and_trigger_a_turn() {
    let dir = tempfile::tempdir().expect("tmp");
    let runner = Arc::new(GateRunner::default());
    let manager = manager(dir.path(), &runner, TaskSettings::default());
    let (sink, mut rx) = Sink::new(false);
    bind_settled_batcher(&manager, api(&sink), 8_000, 24_000);

    let record = manager
        .start(background(dir.path(), "Steered", "quick job"))
        .expect("start");
    next_message(&mut rx).await;

    let sent = lock(&sink.sent);
    assert_eq!(sent.len(), 1);
    let (message, options) = &sent[0];
    assert_eq!(message.custom_type, "task-result");
    assert_eq!(options.deliver_as, Some(DeliverAs::Steer));
    assert!(options.trigger_turn);
    drop(sent);
    assert!(sink.texts()[0].contains(&format!("id=\"{}\"", record.id)));
}

/// §5 test 1 and §5.1 step 1: a result the parent recorded gets its delivered marker.
#[tokio::test]
async fn undelivered_result_is_delivered_at_start_and_marked() {
    let dir = tempfile::tempdir().expect("tmp");
    let runner = Arc::new(GateRunner::default());
    let manager = manager(dir.path(), &runner, TaskSettings::default());
    let (sink, mut rx) = Sink::new(true);
    bind_settled_batcher(&manager, api(&sink), 8_000, 24_000);
    let mut record = left_behind("Finished", "completed", None);
    record.finished_at_ms = Some(2);
    manager.state().save(&record).expect("save");
    std::fs::write(manager.state().output_path("Finished"), "the answer").expect("output");

    assert_eq!(manager.recover(SESSION), ["Finished"]);
    next_message(&mut rx).await;
    let texts = sink.texts();
    assert_eq!(texts.len(), 1);
    assert!(texts[0].contains("id=\"Finished\""), "{}", texts[0]);
    assert!(texts[0].contains("the answer"), "{}", texts[0]);
    assert_eq!(
        lock(&sink.sent)[0].1.deliver_as,
        Some(DeliverAs::Steer),
        "found results start a turn at once"
    );
    assert!(lock(&sink.sent)[0].1.trigger_turn);

    // Not marked until the host recorded the message.
    assert!(
        manager
            .state()
            .load("Finished")
            .expect("record")
            .delivered_at_ms
            .is_none()
    );
    lock(&sink.receipts)[0].resolve_delivered();
    assert!(
        manager
            .state()
            .load("Finished")
            .expect("record")
            .delivered_at_ms
            .is_some()
    );
}

/// §5 test 2: a delivered result is never sent again; another session's record is not touched.
#[tokio::test]
async fn delivered_or_foreign_records_are_not_sent() {
    let dir = tempfile::tempdir().expect("tmp");
    let runner = Arc::new(GateRunner::default());
    let manager = manager(dir.path(), &runner, TaskSettings::default());
    let (sink, _rx) = Sink::new(false);
    bind_settled_batcher(&manager, api(&sink), 8_000, 24_000);
    let mut delivered = left_behind("Seen", "completed", None);
    delivered.delivered_at_ms = Some(5);
    manager.state().save(&delivered).expect("save");
    let mut foreign = left_behind("Theirs", "completed", None);
    foreign.owner_session = Some("someone-else".into());
    manager.state().save(&foreign).expect("save");

    assert!(manager.recover(SESSION).is_empty());
    assert!(lock(&sink.sent).is_empty());
}

/// §5 test 3: a run whose child is gone is settled from the child's transcript, then delivered.
#[tokio::test]
async fn orphaned_run_is_settled_from_its_transcript() {
    let dir = tempfile::tempdir().expect("tmp");
    let runner = Arc::new(GateRunner::default());
    let manager = manager(dir.path(), &runner, TaskSettings::default());
    let (sink, mut rx) = Sink::new(false);
    bind_settled_batcher(&manager, api(&sink), 8_000, 24_000);
    manager
        .state()
        .save(&left_behind("Gone", "running", None))
        .expect("save");
    let sessions = manager.state().sessions_dir();
    std::fs::create_dir_all(&sessions).expect("sessions");
    let transcript = [
        serde_json::json!({"type": "session", "id": "Gone-child"}),
        serde_json::json!({"type": "message", "message": {"role": "assistant", "content": [],
            "stopReason": "stop"}}),
    ]
    .map(|line| line.to_string())
    .join("\n");
    std::fs::write(sessions.join("Gone-child.jsonl"), transcript).expect("transcript");

    assert_eq!(manager.recover(SESSION), ["Gone"]);
    assert_eq!(
        manager.state().load("Gone").expect("record").status,
        TaskStatus::Completed
    );
    next_message(&mut rx).await;
    assert!(sink.texts()[0].contains("id=\"Gone\""));
}

/// §5 test 6: a refused wake leaves the marker absent, so the next start delivers it again.
#[tokio::test]
async fn failed_receipt_is_delivered_again_next_start() {
    let dir = tempfile::tempdir().expect("tmp");
    let runner = Arc::new(GateRunner::default());
    let manager = manager(dir.path(), &runner, TaskSettings::default());
    let (sink, mut rx) = Sink::new(true);
    bind_settled_batcher(&manager, api(&sink), 8_000, 24_000);
    manager
        .state()
        .save(&left_behind("Retry", "failed", None))
        .expect("save");

    assert_eq!(manager.recover(SESSION), ["Retry"]);
    next_message(&mut rx).await;
    lock(&sink.receipts)[0].resolve_failed("cleared before it was recorded");
    assert!(
        manager
            .state()
            .load("Retry")
            .expect("record")
            .delivered_at_ms
            .is_none()
    );

    assert_eq!(manager.recover(SESSION), ["Retry"]);
    next_message(&mut rx).await;
    assert_eq!(sink.texts().len(), 2);
    lock(&sink.receipts)[1].resolve_delivered();
    assert!(manager.recover(SESSION).is_empty());
}

/// A child process the test controls: it carries the record's `--session-id` and exits when its
/// stdin closes. Returns once the child has printed its ready line, so it has exec'd and its
/// command line is the one recovery matches (a forked child still shows the test binary's).
#[cfg(unix)]
async fn live_child(session_id: &str) -> tokio::process::Child {
    use tokio::io::AsyncBufReadExt;
    let mut child = tokio::process::Command::new("sh")
        .args([
            "-c",
            "echo ready; read line",
            "sh",
            "--session-id",
            session_id,
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("spawn sh");
    let stdout = child.stdout.take().expect("child stdout");
    let mut line = String::new();
    tokio::time::timeout(
        LIMIT,
        tokio::io::BufReader::new(stdout).read_line(&mut line),
    )
    .await
    .expect("child ready in time")
    .expect("read ready line");
    assert_eq!(line.trim(), "ready");
    child
}

/// §5 test 4: a child still running is re-attached, stays live (counted like a run started
/// here) and is delivered once when it exits.
#[cfg(unix)]
#[tokio::test]
async fn running_child_is_reattached_and_delivered_when_it_exits() {
    let dir = tempfile::tempdir().expect("tmp");
    let runner = Arc::new(GateRunner::default());
    let manager = manager(dir.path(), &runner, TaskSettings::default());
    let (sink, mut rx) = Sink::new(false);
    bind_settled_batcher(&manager, api(&sink), 8_000, 24_000);
    let mut child = live_child("Alive-child").await;
    let mut record = left_behind("Alive", "running", child.id());
    record.pid_started_at_ms = Some(maho_task::record::now_ms());
    manager.state().save(&record).expect("save");

    assert!(
        manager.recover(SESSION).is_empty(),
        "nothing to deliver until it exits"
    );
    assert_eq!(
        manager.get("Alive").expect("record").status,
        TaskStatus::Running,
        "a re-attached run is live, not interrupted"
    );
    assert!(lock(&sink.sent).is_empty());

    drop(child.stdin.take());
    child.wait().await.expect("child exits");
    next_message(&mut rx).await;
    assert_eq!(sink.texts().len(), 1);
    assert!(sink.texts()[0].contains("id=\"Alive\""));
    let settled = manager.wait("Alive", Some(LIMIT)).await.expect("record");
    assert_eq!(settled.status, TaskStatus::Interrupted, "no transcript");
    assert!(manager.recover(SESSION).is_empty(), "delivered once");
}

/// §5 test 5: with `task.resume_children: false` a running child is not followed: the record is
/// interrupted and delivered at once.
#[cfg(unix)]
#[tokio::test]
async fn resume_children_off_interrupts_and_delivers() {
    let dir = tempfile::tempdir().expect("tmp");
    let runner = Arc::new(GateRunner::default());
    let settings = TaskSettings {
        resume_children: false,
        ..TaskSettings::default()
    };
    let manager = manager(dir.path(), &runner, settings);
    let (sink, mut rx) = Sink::new(false);
    bind_settled_batcher(&manager, api(&sink), 8_000, 24_000);
    let mut child = live_child("Kept-child").await;
    let mut record = left_behind("Kept", "running", child.id());
    record.pid_started_at_ms = Some(maho_task::record::now_ms());
    manager.state().save(&record).expect("save");

    assert_eq!(manager.recover(SESSION), ["Kept"]);
    assert_eq!(
        manager.state().load("Kept").expect("record").status,
        TaskStatus::Interrupted
    );
    next_message(&mut rx).await;
    assert!(sink.texts()[0].contains("id=\"Kept\""));

    drop(child.stdin.take());
    child.wait().await.expect("child exits");
}

/// §6 test 2: a result that settles while the session is held is sent only after the release,
/// exactly once.
#[tokio::test]
async fn results_settled_during_a_hold_wait_for_the_release() {
    let dir = tempfile::tempdir().expect("tmp");
    let runner = Arc::new(GateRunner::default());
    let manager = manager(dir.path(), &runner, TaskSettings::default());
    let (sink, _rx) = Sink::new(false);
    bind_settled_batcher(&manager, api(&sink), 8_000, 24_000);
    let (settled_tx, mut settled_rx) = mpsc::unbounded_channel();
    manager.set_on_settled(Some(Arc::new(move |record: &TaskRecord, _: &str| {
        let _ = settled_tx.send(record.id.clone());
    })));

    let record = manager
        .start(background(dir.path(), "Held", "hold until released"))
        .expect("start");
    let _running = tokio::time::timeout(LIMIT, runner.started.acquire())
        .await
        .expect("the run started")
        .expect("permit");
    manager.hold(7);
    runner.gate.add_permits(1);
    let settled = tokio::time::timeout(LIMIT, settled_rx.recv())
        .await
        .expect("the run settled")
        .expect("channel open");
    assert_eq!(settled, record.id);
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert!(lock(&sink.sent).is_empty(), "nothing is sent while held");

    assert!(!manager.release(6), "an older resume does not release");
    assert!(manager.release(7));
    manager.wait(&record.id, Some(LIMIT)).await.expect("record");
    assert_eq!(sink.texts().len(), 1);
    assert!(sink.texts()[0].contains(&format!("id=\"{}\"", record.id)));
}
