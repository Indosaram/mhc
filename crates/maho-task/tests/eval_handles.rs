//! The agent eval handle host (`docs/cleanroom/specs/delegation-defaults.md` §2.5, tests 6-11)
//! over a fake runner. Asynchronous steps await the exact signal with a bounded timeout.
use maho_ext_api::{
    EvalHandleCallContext, EvalHandleKind, EvalHandleOutcome, EvalHandleOutputRequest,
    EvalHandlePhase, EvalHandleRef, ExtensionFailure, SharedEvalHandleHost,
};
use maho_lsp::hooks::HookChain;
use maho_task::runner::BoxFuture;
use maho_task::{
    CancelToken, Lineage, RunOutcome, RunSpec, TaskExtension, TaskRecord, TaskRunner, TaskScope,
    TaskStatus,
};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

const BOUND: Duration = Duration::from_secs(10);

/// Prompts starting with `hold` finish after a gate permit, `wait` only when cancelled, `fail`
/// fail with an error, `lines` answer with 50 lines; anything else answers at once.
struct Runner {
    started: tokio::sync::Semaphore,
    gate: tokio::sync::Semaphore,
}

impl Default for Runner {
    fn default() -> Self {
        Self {
            started: tokio::sync::Semaphore::new(0),
            gate: tokio::sync::Semaphore::new(0),
        }
    }
}

impl TaskRunner for Runner {
    fn run<'a>(
        &'a self,
        spec: &'a RunSpec,
        cancel: CancelToken,
        on_start: Box<dyn FnOnce(Option<u32>) + Send + 'a>,
    ) -> BoxFuture<'a, RunOutcome> {
        Box::pin(async move {
            on_start(None);
            self.started.add_permits(1);
            let answer = |text: String| {
                std::fs::write(&spec.output_path, text).expect("write the answer");
                RunOutcome {
                    exit_code: Some(0),
                    ..RunOutcome::default()
                }
            };
            if spec.prompt.starts_with("hold") {
                tokio::select! {
                    permit = self.gate.acquire() => {
                        permit.expect("gate open").forget();
                        answer("final answer".to_owned())
                    }
                    () = cancel.cancelled() => RunOutcome { cancelled: true, ..RunOutcome::default() },
                }
            } else if spec.prompt.starts_with("wait") {
                cancel.cancelled().await;
                RunOutcome {
                    cancelled: true,
                    ..RunOutcome::default()
                }
            } else if spec.prompt.starts_with("fail") {
                RunOutcome {
                    exit_code: Some(1),
                    error: Some("boom: the child crashed".to_owned()),
                    ..RunOutcome::default()
                }
            } else if spec.prompt.starts_with("lines") {
                answer(
                    (1..=50)
                        .map(|n| format!("line {n}"))
                        .collect::<Vec<_>>()
                        .join("\n"),
                )
            } else {
                answer(format!("done: {}", spec.prompt))
            }
        })
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    scope: TaskScope,
    runner: Arc<Runner>,
    host: SharedEvalHandleHost,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let runner = Arc::new(Runner::default());
    let config = TaskExtension {
        agent_dir: None,
        runner: Arc::clone(&runner) as Arc<dyn TaskRunner>,
        available_models: Arc::new(|| vec!["p/m".to_owned()]),
        isolation: None,
        observers: Vec::new(),
        hooks: HookChain::default(),
        addons: Vec::new(),
    };
    // One state directory for every session, so another session finds the record (fencing).
    let view = json!({"task": {"state_dir": dir.path().join("state")}});
    let scope = TaskScope::detached_in(
        config,
        dir.path().to_path_buf(),
        "S",
        view,
        Lineage::default(),
    );
    let host = scope.eval_handle_host();
    Fixture {
        _dir: dir,
        scope,
        runner,
        host,
    }
}

impl Fixture {
    fn start(&self, name: &str, task: &str) -> TaskRecord {
        let request = self
            .scope
            .request(&json!({"task": task, "name": name, "model": "p/m"}), None)
            .expect("spawn request");
        self.scope.manager().start(request).expect("start")
    }

    async fn reached_runner(&self) {
        tokio::time::timeout(BOUND, self.runner.started.acquire())
            .await
            .expect("the run reaches the runner in time")
            .expect("started permit")
            .forget();
    }

    async fn settled(&self, id: &str) -> TaskRecord {
        let record = self
            .scope
            .manager()
            .wait(id, Some(BOUND))
            .await
            .expect("record");
        assert!(!record.status.is_active(), "{id} settled in time");
        record
    }
}

fn agent(id: &str, run_epoch: i64) -> EvalHandleRef {
    EvalHandleRef {
        kind: EvalHandleKind::Agent,
        id: id.to_owned(),
        run_epoch,
    }
}

fn owner(session: &str) -> EvalHandleCallContext {
    EvalHandleCallContext {
        owner_session_id: session.to_owned(),
        signal: None,
    }
}

fn code<T>(result: Result<T, ExtensionFailure>) -> Option<String> {
    result.err().and_then(|failure| failure.code)
}

/// RevTask #8: a watch whose update stream is dropped without `close` (a cell killed mid-wait)
/// still ends, exactly once, so the listener feeding it does not outlive it.
#[tokio::test]
async fn given_a_watch_when_its_stream_is_dropped_without_close_then_it_ends_once() {
    // Given a watch whose end is counted.
    let (_sender, changes) = tokio::sync::broadcast::channel::<()>(4);
    let ended = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = Arc::clone(&ended);
    let watch = maho_task::eval_handles::watch_changes(
        &[agent("T", 1)],
        Vec::new(),
        changes,
        |_| None,
        move || {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        },
    );
    let close = Arc::clone(&watch.close);
    // When it is dropped without being closed, and closed afterwards.
    drop(watch);
    let after_drop = ended.load(std::sync::atomic::Ordering::SeqCst);
    close();
    // Then it ended on the drop and not again on the late close.
    assert_eq!(after_drop, 1);
    assert_eq!(ended.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn given_a_running_task_when_watched_then_one_succeeded_update_follows_completion() {
    let f = fixture();
    let task = f.start("T", "hold, then answer");
    f.reached_runner().await;

    let watch = f
        .host
        .watch(vec![agent(&task.id, 1)], owner("S"))
        .await
        .expect("watch");
    assert_eq!(watch.initial.len(), 1);
    assert_eq!(watch.initial[0].phase, EvalHandlePhase::Pending);
    let first_revision = watch.initial[0].revision;
    let mut updates = watch.updates;

    f.runner.gate.add_permits(1);
    let update = tokio::time::timeout(
        BOUND,
        std::future::poll_fn(|context| updates.as_mut().poll_next(context)),
    )
    .await
    .expect("an update arrives in time")
    .expect("the stream is open");
    assert_eq!(update.phase, EvalHandlePhase::Succeeded);
    assert!(update.revision > first_revision);
    let another = std::future::poll_fn(|context| {
        std::task::Poll::Ready(updates.as_mut().poll_next(context).is_ready())
    })
    .await;
    assert!(!another, "exactly one update for the completion");
    (watch.close)();

    match f
        .host
        .result(agent(&task.id, 1), owner("S"))
        .await
        .expect("result")
    {
        EvalHandleOutcome::Fulfilled { value, .. } => assert_eq!(value, json!("final answer")),
        EvalHandleOutcome::Rejected { error, .. } => panic!("rejected: {error:?}"),
    }
}

#[tokio::test]
async fn given_another_session_when_it_uses_the_handle_then_every_operation_is_forbidden() {
    let f = fixture();
    let task = f.start("T", "wait for cancel");
    f.reached_runner().await;
    let reference = agent(&task.id, 1);
    let forbidden = Some("eval_handle_forbidden".to_owned());

    assert_eq!(
        code(f.host.watch(vec![reference.clone()], owner("S2")).await),
        forbidden
    );
    assert_eq!(
        code(f.host.result(reference.clone(), owner("S2")).await),
        forbidden
    );
    assert_eq!(
        code(
            f.host
                .send(reference.clone(), "hello".to_owned(), owner("S2"))
                .await
        ),
        forbidden
    );
    assert_eq!(
        code(f.host.cancel(reference.clone(), owner("S2")).await),
        forbidden
    );
    assert_eq!(
        code(
            f.host
                .output(reference, EvalHandleOutputRequest::default(), owner("S2"))
                .await
        ),
        forbidden
    );
    assert!(
        f.scope
            .manager()
            .get(&task.id)
            .expect("record")
            .status
            .is_active()
    );
}

#[tokio::test]
async fn given_a_resumed_task_when_cancelled_through_handles_then_only_the_current_run_stops() {
    let f = fixture();
    let task = f.start("T", "answer at once");
    f.reached_runner().await;
    f.settled(&task.id).await;
    let resumed = f
        .scope
        .manager()
        .resume(&task.id, Some("wait for cancel"), true)
        .expect("resume");
    assert_eq!(resumed.runs, 2);
    f.reached_runner().await;

    assert_eq!(
        code(f.host.cancel(agent(&task.id, 1), owner("S")).await),
        Some("eval_handle_stale".to_owned())
    );
    assert!(
        f.scope
            .manager()
            .get(&task.id)
            .expect("record")
            .status
            .is_active(),
        "an old handle never cancels the newer run"
    );

    let receipt = f
        .host
        .cancel(agent(&task.id, 2), owner("S"))
        .await
        .expect("cancel");
    assert!(receipt.cancelled);
    assert_eq!(receipt.phase, EvalHandlePhase::Cancelled);
    let again = f
        .host
        .cancel(agent(&task.id, 2), owner("S"))
        .await
        .expect("cancel again");
    assert!(!again.cancelled);
    assert_eq!(again.phase, EvalHandlePhase::Cancelled);
}

#[tokio::test]
async fn given_a_failed_task_when_its_result_is_read_then_it_is_rejected_with_the_error() {
    let f = fixture();
    let task = f.start("T", "fail please");
    assert_eq!(f.settled(&task.id).await.status, TaskStatus::Failed);
    match f
        .host
        .result(agent(&task.id, 1), owner("S"))
        .await
        .expect("result")
    {
        EvalHandleOutcome::Rejected { error, .. } => {
            assert_eq!(error.code, "eval_agent_failed");
            assert!(error.message.contains("boom"), "{}", error.message);
        }
        EvalHandleOutcome::Fulfilled { value, .. } => panic!("fulfilled: {value}"),
    }
}

#[tokio::test]
async fn given_a_fifty_line_transcript_when_the_tail_is_read_then_the_last_lines_come_back() {
    let f = fixture();
    let task = f.start("T", "lines please");
    assert_eq!(f.settled(&task.id).await.status, TaskStatus::Completed);
    let output = f
        .host
        .output(
            agent(&task.id, 1),
            EvalHandleOutputRequest {
                tail: true,
                offset: None,
                limit: Some(5),
            },
            owner("S"),
        )
        .await
        .expect("output");
    assert_eq!(output.text, "line 46\nline 47\nline 48\nline 49\nline 50");
    assert_eq!(output.total, 50);
    assert!(output.truncated);
}

#[tokio::test]
async fn given_no_such_task_when_watched_then_the_handle_is_lost() {
    let f = fixture();
    let watch = f
        .host
        .watch(vec![agent("Nope", 1)], owner("S"))
        .await
        .expect("watch");
    assert_eq!(watch.initial[0].phase, EvalHandlePhase::Lost);
    assert_eq!(watch.initial[0].host_status, "missing");
    (watch.close)();
}
