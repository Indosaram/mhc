//! Reporting of delegated work to the rest of the session (`docs/cleanroom/specs/task-integration.md`
//! §1 and §3): the footer status value (`omo-task` here, `omo-dag` from `maho-workflow`) and the
//! `wake_source_state` events (`senpi-task` here, `omo-dag` from `maho-workflow`) that keep a parent
//! busy while its children work.
//!
//! A producer is an [`ActivitySource`] (what is counted) driven by an [`ActivityReporter`] (when it
//! is published). [`register_activity`] wires a reporter to a session's events.
use crate::extension::TaskScope;
use crate::manager::{ChangeListener, TaskManager, unique_listener_key};
use crate::record::{OwnerKind, TaskRecord, TaskStatus};
use maho_ext_api::{
    BackgroundTaskStatus, BusSubscription, EventBus, EventKind, EventResult, ExtensionApi,
    ExtensionContext, ExtensionEvent, ExtensionMode, InputSource,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

/// Footer status key of background tasks (interface fact).
pub const TASK_STATUS_KEY: &str = "omo-task";
/// Footer status key of workflow runs (interface fact).
pub const DAG_STATUS_KEY: &str = "omo-dag";
/// Wake source of background tasks (interface fact).
pub const TASK_WAKE_SOURCE: &str = "senpi-task";
/// Wake source of workflow runs (interface fact).
pub const DAG_WAKE_SOURCE: &str = "omo-dag";
/// Event channel of wake source states (interface fact).
pub const WAKE_SOURCE_STATE_EVENT: &str = "wake_source_state";
/// Event channel on which consumers ask every producer for its current state (interface fact).
pub const WAKE_SOURCE_STATE_REQUEST: &str = "wake_source_state_request";

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// One unit of work shown in the footer: a task, or a workflow run with its node counts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActivityUnit {
    pub id: String,
    /// Still queued or running (opens and keeps open the footer window).
    pub active: bool,
    /// What the unit adds to the footer value.
    pub counts: BackgroundTaskStatus,
}

/// One child the parent waits for (an item of a `wake_source_state` event).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WakeItem {
    pub id: String,
    pub description: String,
    pub started_at_ms: u64,
}

/// What a source reports right now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActivitySnapshot {
    pub units: Vec<ActivityUnit>,
    /// Children that keep the parent waiting, in a stable order.
    pub waiting: Vec<WakeItem>,
    /// One mark per child a print run stays up for (`awaitedCount`), because its notice will wake
    /// this session. A mark changes with the child's progress, so progress is published too.
    /// `None`: no session is followed, and no count is published.
    pub awaited: Option<Vec<String>>,
}

/// What a producer counts, for one session at a time.
pub trait ActivitySource: Send + Sync {
    /// Starts following `session_id`; `changed` is called whenever the snapshot may differ.
    fn bind(&self, session_id: &str, changed: ChangeListener);
    /// Stops following the bound session.
    fn unbind(&self);
    /// The bound session's state (empty when unbound).
    fn snapshot(&self) -> ActivitySnapshot;
}

/// The `wake_source_state` payload of `source` in the state `snapshot`.
pub fn wake_payload(source: &str, snapshot: &ActivitySnapshot) -> Value {
    let mut payload = json!({
        "source": source,
        "kind": "children",
        "activeCount": snapshot.waiting.len(),
        "items": snapshot
            .waiting
            .iter()
            .map(|item| json!({
                "id": item.id,
                "description": item.description,
                "startedAtMs": item.started_at_ms,
            }))
            .collect::<Vec<_>>(),
    });
    if let Some(awaited) = &snapshot.awaited {
        payload["awaitedCount"] = json!(awaited.len());
    }
    payload
}

fn add_counts(sum: &mut BackgroundTaskStatus, counts: &BackgroundTaskStatus) {
    sum.running += counts.running;
    sum.completed += counts.completed;
    sum.total += counts.total;
    sum.queued += counts.queued;
    sum.paused += counts.paused;
    sum.failed += counts.failed;
}

/// The footer window (task-integration.md §1.4): it opens when a unit becomes active while none
/// was, counts the units seen active since, and settles when none is active any more. A settled
/// window keeps its final tally until it is cleared.
#[derive(Debug, Default)]
pub struct StatusWindow {
    members: BTreeMap<String, BackgroundTaskStatus>,
    open: bool,
}

impl StatusWindow {
    /// Applies the current units and returns the tally (`None` = nothing to show).
    pub fn update(&mut self, units: &[ActivityUnit]) -> Option<BackgroundTaskStatus> {
        let any_active = units.iter().any(|unit| unit.active);
        if !self.open && any_active {
            self.members.clear();
            self.open = true;
        }
        if self.open {
            for unit in units {
                if unit.active || self.members.contains_key(&unit.id) {
                    self.members.insert(unit.id.clone(), unit.counts);
                }
            }
            self.open = any_active;
        }
        self.tally()
    }

    pub fn tally(&self) -> Option<BackgroundTaskStatus> {
        if self.members.is_empty() {
            return None;
        }
        let mut sum = BackgroundTaskStatus::default();
        for counts in self.members.values() {
            add_counts(&mut sum, counts);
        }
        Some(sum)
    }

    /// No unit of the window is active.
    pub fn settled(&self) -> bool {
        !self.open
    }

    pub fn clear(&mut self) {
        self.members.clear();
        self.open = false;
    }
}

/// Sets (`Some`) or clears (`None`) a footer status value.
pub type StatusSink = Arc<dyn Fn(&str, Option<&str>) + Send + Sync>;
/// Publishes one `wake_source_state` payload.
pub type WakeSink = Arc<dyn Fn(&Value) + Send + Sync>;

#[derive(Default)]
struct ReporterState {
    bound: bool,
    generation: u64,
    changes: Option<Arc<Notify>>,
    status: Option<StatusSink>,
    window: StatusWindow,
    published: Option<BackgroundTaskStatus>,
    waiting: Option<Vec<String>>,
    awaited: Option<Vec<String>>,
}

/// Publishes one source's footer value and wake source state for the current session.
pub struct ActivityReporter {
    status_key: &'static str,
    wake_source: &'static str,
    source: Arc<dyn ActivitySource>,
    wake: WakeSink,
    state: Mutex<ReporterState>,
}

impl ActivityReporter {
    pub fn new(
        status_key: &'static str,
        wake_source: &'static str,
        source: Arc<dyn ActivitySource>,
        wake: WakeSink,
    ) -> Arc<Self> {
        Arc::new(Self {
            status_key,
            wake_source,
            source,
            wake,
            state: Mutex::default(),
        })
    }

    /// Follows `session_id` (replacing any earlier session) and reports its state at once, also
    /// when nothing runs, so a reload clears stale state. `status` is `None` outside the TUI: the
    /// footer value is then never published.
    pub fn start(self: &Arc<Self>, session_id: &str, status: Option<StatusSink>) {
        self.release(false);
        let changes = Arc::new(Notify::new());
        let generation = {
            let mut state = lock(&self.state);
            state.generation += 1;
            state.bound = true;
            state.changes = Some(Arc::clone(&changes));
            state.status = status;
            state.window.clear();
            state.published = None;
            state.waiting = None;
            state.generation
        };
        let notify = Arc::clone(&changes);
        self.source
            .bind(session_id, Arc::new(move || notify.notify_one()));
        self.refresh(true);
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                let reporter = Arc::downgrade(self);
                runtime.spawn(async move {
                    loop {
                        changes.notified().await;
                        let Some(reporter) = reporter.upgrade() else {
                            return;
                        };
                        if !reporter.is_current(generation) {
                            return;
                        }
                        reporter.refresh(false);
                    }
                });
            }
            Err(_) => maho_ext_api::diagnostic(&format!(
                "{}: no async runtime; delegated work is reported only when asked",
                self.wake_source
            )),
        }
    }

    fn is_current(&self, generation: u64) -> bool {
        let state = lock(&self.state);
        state.bound && state.generation == generation
    }

    /// Stops following the session (shutdown): clears the footer value and reports that nothing
    /// is waited for any more.
    pub fn stop(&self) {
        self.release(true);
    }

    fn release(&self, announce: bool) {
        let (status, published, changes) = {
            let mut state = lock(&self.state);
            if !std::mem::replace(&mut state.bound, false) {
                return;
            }
            state.generation += 1;
            state.window.clear();
            state.waiting = None;
            (
                state.status.take(),
                state.published.take(),
                state.changes.take(),
            )
        };
        if let Some(changes) = changes {
            // Wakes the refresh loop so it sees the new generation and ends.
            changes.notify_one();
        }
        self.source.unbind();
        if let (Some(sink), Some(_)) = (status, published) {
            sink(self.status_key, None);
        }
        if announce {
            (self.wake)(&wake_payload(
                self.wake_source,
                &ActivitySnapshot::default(),
            ));
        }
    }

    /// Re-reads the source and publishes what changed. `force_wake` publishes the wake source
    /// state even when its children are unchanged (a `wake_source_state_request`).
    pub fn refresh(&self, force_wake: bool) {
        let (status, wake) = {
            let mut state = lock(&self.state);
            if !state.bound {
                drop(state);
                if force_wake {
                    (self.wake)(&wake_payload(
                        self.wake_source,
                        &ActivitySnapshot::default(),
                    ));
                }
                return;
            }
            let snapshot = self.source.snapshot();
            let tally = state.window.update(&snapshot.units);
            let status = if tally == state.published {
                None
            } else {
                state.published = tally;
                state.status.clone().map(|sink| (sink, tally))
            };
            let ids: Vec<String> = snapshot
                .waiting
                .iter()
                .map(|item| item.id.clone())
                .collect();
            let changed = state.waiting.as_ref() != Some(&ids) || state.awaited != snapshot.awaited;
            let wake = if force_wake || changed {
                let payload = wake_payload(self.wake_source, &snapshot);
                state.waiting = Some(ids);
                state.awaited = snapshot.awaited;
                Some(payload)
            } else {
                None
            };
            (status, wake)
        };
        // Sinks run outside the lock: a wake consumer may ask for the state again synchronously.
        if let Some((sink, tally)) = status {
            self.publish(&sink, tally);
        }
        if let Some(payload) = wake {
            (self.wake)(&payload);
        }
    }

    fn publish(&self, sink: &StatusSink, tally: Option<BackgroundTaskStatus>) {
        match tally.map(|tally| serde_json::to_string(&tally)) {
            None => sink(self.status_key, None),
            Some(Ok(text)) => sink(self.status_key, Some(&text)),
            Some(Err(error)) => maho_ext_api::diagnostic(&format!(
                "{}: cannot encode the footer status: {error}",
                self.status_key
            )),
        }
    }

    /// The parent's turn ended: a settled window without failures is cleared.
    pub fn agent_end(&self) {
        self.clear_settled(|tally| tally.failed == 0);
    }

    /// The user submitted input: a settled window is cleared, failures included.
    pub fn user_input(&self) {
        self.clear_settled(|_| true);
    }

    fn clear_settled(&self, when: impl FnOnce(&BackgroundTaskStatus) -> bool) {
        let sink = {
            let mut state = lock(&self.state);
            if !state.window.settled() {
                return;
            }
            let Some(tally) = state.window.tally() else {
                return;
            };
            if !when(&tally) {
                return;
            }
            state.window.clear();
            if state.published.take().is_some() {
                state.status.clone()
            } else {
                None
            }
        };
        if let Some(sink) = sink {
            sink(self.status_key, None);
        }
    }
}

/// Whether a session in `mode` shows the footer value (only the TUI; RPC clients use their own
/// channel).
pub fn publishes_status(mode: ExtensionMode) -> bool {
    mode == ExtensionMode::Tui
}

fn status_sink(ctx: &ExtensionContext) -> Option<StatusSink> {
    if !publishes_status(ctx.mode) {
        return None;
    }
    let ui = Arc::clone(&ctx.ui);
    Some(Arc::new(move |key: &str, text: Option<&str>| {
        ui.set_status(key, text);
    }))
}

/// A wake sink that emits on `events`.
pub fn bus_wake_sink(events: EventBus) -> WakeSink {
    Arc::new(move |payload: &Value| {
        // A bus whose runtime was replaced (reload) belongs to a session that is gone; the new
        // registration reports for the new one.
        let _ = events.try_emit(WAKE_SOURCE_STATE_EVENT, payload);
    })
}

/// Answers every `wake_source_state_request` on `events` with `reporter`'s state. The handler
/// lives as long as the returned subscription.
pub fn answer_requests(events: &EventBus, reporter: &Arc<ActivityReporter>) -> BusSubscription {
    let reporter = Arc::downgrade(reporter);
    events.on(
        WAKE_SOURCE_STATE_REQUEST,
        Arc::new(move |_payload: &Value| {
            if let Some(reporter) = reporter.upgrade() {
                reporter.refresh(true);
            }
        }),
    )
}

/// Reports `source` for the sessions of `api`: footer status `status_key` (TUI only) and wake
/// source `wake_source`, from session start to shutdown.
pub fn register_activity(
    api: &mut ExtensionApi,
    status_key: &'static str,
    wake_source: &'static str,
    source: Arc<dyn ActivitySource>,
) {
    let reporter = ActivityReporter::new(
        status_key,
        wake_source,
        source,
        bus_wake_sink(api.events.clone()),
    );
    let subscription = Arc::new(Mutex::new(Some(answer_requests(&api.events, &reporter))));
    let start = Arc::clone(&reporter);
    api.on(
        EventKind::SessionStart,
        Arc::new(move |_event, ctx| {
            start.start(ctx.session_manager.session_id(), status_sink(ctx));
            Box::pin(async { Ok(EventResult::None) })
        }),
    );
    let turn = Arc::clone(&reporter);
    api.on(
        EventKind::AgentEnd,
        Arc::new(move |_event, _ctx| {
            turn.agent_end();
            Box::pin(async { Ok(EventResult::None) })
        }),
    );
    let input = Arc::clone(&reporter);
    api.on(
        EventKind::Input,
        Arc::new(move |event, _ctx| {
            if let ExtensionEvent::Input(event) = &*event
                && event.source != InputSource::Extension
            {
                input.user_input();
            }
            Box::pin(async { Ok(EventResult::None) })
        }),
    );
    api.on(
        EventKind::SessionShutdown,
        Arc::new(move |_event, _ctx| {
            // The request handler is kept for as long as this registration's handlers live.
            let _retained = &subscription;
            reporter.stop();
            Box::pin(async { Ok(EventResult::None) })
        }),
    );
}

/// Counted by `omo-task` and `senpi-task`: this session's background tasks that are not workflow
/// nodes (those are reported with their run).
fn counted(record: &TaskRecord, session_id: &str) -> bool {
    record.background
        && record.owner_session.as_deref() == Some(session_id)
        && record.owner_kind != Some(OwnerKind::Workflow)
}

/// What one task adds to the footer value: an active task of a held session (task-integration.md
/// §6) counts as paused instead of running or queued.
fn task_counts(status: TaskStatus, held: bool) -> BackgroundTaskStatus {
    let mut counts = BackgroundTaskStatus {
        total: 1,
        ..BackgroundTaskStatus::default()
    };
    match status {
        TaskStatus::Running | TaskStatus::Queued if held => counts.paused = 1,
        TaskStatus::Running => counts.running = 1,
        TaskStatus::Queued => counts.queued = 1,
        TaskStatus::Completed => counts.completed = 1,
        TaskStatus::Failed | TaskStatus::Interrupted => counts.failed = 1,
        TaskStatus::Cancelled => {}
    }
    counts
}

/// The task units and waiting children of `session_id` in `manager`. A child stays waited for
/// until its run left the manager, which happens after its result was handed to the parent. A print
/// run stays up for the same children, each marked with its turns so far, but for none while the
/// session is held: their results then wait for the release and wake nobody.
pub fn task_snapshot(manager: &TaskManager, session_id: &str) -> ActivitySnapshot {
    let mut snapshot = ActivitySnapshot::default();
    let mut awaited = Vec::new();
    let held = manager.is_held();
    for record in manager.list() {
        if !counted(&record, session_id) {
            continue;
        }
        let active = record.status.is_active();
        if active || manager.live_here(&record.id) {
            if !held {
                awaited.push(format!("{}:{}", record.id, record.turns.unwrap_or(0)));
            }
            snapshot.waiting.push(WakeItem {
                id: record.id.clone(),
                description: record.display_label().to_owned(),
                started_at_ms: record.started_at_ms,
            });
        }
        snapshot.units.push(ActivityUnit {
            counts: task_counts(record.status, held),
            id: record.id,
            active,
        });
    }
    snapshot.awaited = Some(awaited);
    snapshot
}

struct BoundManager {
    session_id: String,
    manager: Arc<TaskManager>,
    listener: String,
}

/// The `omo-task` / `senpi-task` source: the bound session's tasks.
pub struct TaskActivity {
    scope: TaskScope,
    bound: Mutex<Option<BoundManager>>,
}

impl TaskActivity {
    pub fn new(scope: TaskScope) -> Self {
        Self {
            scope,
            bound: Mutex::default(),
        }
    }
}

impl ActivitySource for TaskActivity {
    fn bind(&self, session_id: &str, changed: ChangeListener) {
        self.unbind();
        let manager = self.scope.for_session(session_id).manager();
        let listener = unique_listener_key("task-activity");
        manager.set_change_listener(
            &listener,
            Some(Arc::new(move |_record: &TaskRecord| changed())),
        );
        *lock(&self.bound) = Some(BoundManager {
            session_id: session_id.to_owned(),
            manager,
            listener,
        });
    }

    fn unbind(&self) {
        if let Some(bound) = lock(&self.bound).take() {
            bound.manager.set_change_listener(&bound.listener, None);
        }
    }

    fn snapshot(&self) -> ActivitySnapshot {
        let bound = lock(&self.bound)
            .as_ref()
            .map(|bound| (bound.session_id.clone(), Arc::clone(&bound.manager)));
        match bound {
            Some((session_id, manager)) => task_snapshot(&manager, &session_id),
            None => ActivitySnapshot::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::bundled_agents;
    use crate::extension::TaskExtension;
    use crate::manager::SpawnRequest;
    use crate::models::ModelChoice;
    use crate::runner::{BoxFuture, CancelToken, RunOutcome, RunSpec, TaskRunner};
    use std::path::Path;
    use std::time::Duration;
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

    const LIMIT: Duration = Duration::from_secs(10);
    const SESSION: &str = "S";

    /// Prompts starting with `hold` wait for a release permit; prompts containing `fail` exit 3.
    struct GateRunner {
        release: tokio::sync::Semaphore,
    }

    impl TaskRunner for GateRunner {
        fn run<'a>(
            &'a self,
            spec: &'a RunSpec,
            _cancel: CancelToken,
            on_start: Box<dyn FnOnce(Option<u32>) + Send + 'a>,
        ) -> BoxFuture<'a, RunOutcome> {
            Box::pin(async move {
                on_start(None);
                if spec.prompt.starts_with("hold")
                    && let Ok(permit) = self.release.acquire().await
                {
                    permit.forget();
                }
                std::fs::write(&spec.output_path, "done").expect("output");
                RunOutcome {
                    exit_code: Some(if spec.prompt.contains("fail") { 3 } else { 0 }),
                    ..RunOutcome::default()
                }
            })
        }
    }

    struct Harness {
        _dir: tempfile::TempDir,
        cwd: std::path::PathBuf,
        runner: Arc<GateRunner>,
        manager: Arc<TaskManager>,
        reporter: Arc<ActivityReporter>,
        status: UnboundedReceiver<Option<String>>,
        last_status: Arc<Mutex<Option<String>>>,
        status_calls: Arc<Mutex<usize>>,
        wake: UnboundedReceiver<Value>,
        order: Arc<Mutex<Vec<String>>>,
    }

    fn scope(dir: &Path, runner: &Arc<GateRunner>) -> TaskScope {
        TaskScope::detached(
            TaskExtension {
                agent_dir: Some(dir.join("agent")),
                runner: Arc::clone(runner) as Arc<dyn TaskRunner>,
                available_models: Arc::new(Vec::<String>::new),
                isolation: None,
                observers: Vec::new(),
                hooks: maho_lsp::hooks::HookChain::default(),
                addons: Vec::new(),
            },
            dir.to_path_buf(),
            SESSION,
            json!({}),
        )
    }

    /// A TUI-like reporter of session `S` whose sinks record every publication in order.
    fn harness() -> Harness {
        let dir = tempfile::tempdir().expect("tmp");
        let cwd = dir.path().to_path_buf();
        let runner = Arc::new(GateRunner {
            release: tokio::sync::Semaphore::new(0),
        });
        let scope = scope(&cwd, &runner);
        let order: Arc<Mutex<Vec<String>>> = Arc::default();
        let (status_tx, status) = unbounded_channel();
        let last_status: Arc<Mutex<Option<String>>> = Arc::default();
        let status_calls: Arc<Mutex<usize>> = Arc::default();
        let (last, calls) = (Arc::clone(&last_status), Arc::clone(&status_calls));
        let status_sink: StatusSink = Arc::new(move |key: &str, text: Option<&str>| {
            assert_eq!(key, TASK_STATUS_KEY);
            *lock(&last) = text.map(str::to_owned);
            *lock(&calls) += 1;
            let _ = status_tx.send(text.map(str::to_owned));
        });
        let (wake_tx, wake) = unbounded_channel();
        let wake_order = Arc::clone(&order);
        let wake_sink: WakeSink = Arc::new(move |payload: &Value| {
            lock(&wake_order).push(format!("wake:{}", payload["activeCount"]));
            let _ = wake_tx.send(payload.clone());
        });
        let reporter = ActivityReporter::new(
            TASK_STATUS_KEY,
            TASK_WAKE_SOURCE,
            Arc::new(TaskActivity::new(scope.clone())),
            wake_sink,
        );
        let manager = scope.for_session(SESSION).manager();
        let delivered = Arc::clone(&order);
        manager.set_on_settled_ack(Some(Arc::new(move |record: &TaskRecord, _text: &str| {
            lock(&delivered).push(format!("delivered:{}", record.id));
            let (ack, done) = tokio::sync::oneshot::channel();
            let _ = ack.send(());
            done
        })));
        reporter.start(SESSION, Some(status_sink));
        Harness {
            _dir: dir,
            cwd,
            runner,
            manager,
            reporter,
            status,
            last_status,
            status_calls,
            wake,
            order,
        }
    }

    impl Harness {
        fn start(&self, name: &str, task: &str, background: bool) -> TaskRecord {
            self.manager
                .start(SpawnRequest {
                    agent: bundled_agents().remove(0),
                    task: task.to_owned(),
                    context: None,
                    name: Some(name.to_owned()),
                    choice: ModelChoice {
                        model: Some("p/m".into()),
                        ..ModelChoice::default()
                    },
                    cwd: self.cwd.clone(),
                    background,
                    isolated: false,
                    group: None,
                    pane: None,
                    quiet: false,
                    owner_session: Some(SESSION.to_owned()),
                    root_session: Some(SESSION.to_owned()),
                    owner_kind: None,
                    options: Default::default(),
                })
                .expect("start")
        }

        async fn status_where(
            &mut self,
            mut accept: impl FnMut(&BackgroundTaskStatus) -> bool,
        ) -> BackgroundTaskStatus {
            tokio::time::timeout(LIMIT, async {
                loop {
                    let text = self.status.recv().await.expect("status sink open");
                    if let Some(tally) = text
                        .as_deref()
                        .and_then(|text| serde_json::from_str::<BackgroundTaskStatus>(text).ok())
                        && accept(&tally)
                    {
                        return tally;
                    }
                }
            })
            .await
            .expect("the expected footer value")
        }

        async fn wake_where(&mut self, mut accept: impl FnMut(&Value) -> bool) -> Value {
            tokio::time::timeout(LIMIT, async {
                loop {
                    let payload = self.wake.recv().await.expect("wake sink open");
                    if accept(&payload) {
                        return payload;
                    }
                }
            })
            .await
            .expect("the expected wake source state")
        }
    }

    fn status(text: &str) -> BackgroundTaskStatus {
        serde_json::from_str(text).expect("status json")
    }

    /// §1.6 test 1.
    #[tokio::test]
    async fn two_running_background_tasks_show_in_the_footer() {
        let mut h = harness();
        h.start("A", "hold a", true);
        h.start("B", "hold b", true);
        h.status_where(|tally| tally.running == 2).await;
        assert_eq!(
            lock(&h.last_status).as_deref(),
            Some(r#"{"running":2,"completed":0,"total":2,"queued":0,"paused":0,"failed":0}"#)
        );
        h.runner.release.add_permits(2);
    }

    /// §1.6 test 2: a failure keeps the tally past the turn end; user input clears it.
    #[tokio::test]
    async fn failed_window_survives_turn_end_until_user_input() {
        let mut h = harness();
        h.start("A", "hold a", true);
        h.start("B", "hold fail", true);
        h.runner.release.add_permits(2);
        let tally = h
            .status_where(|tally| tally.running == 0 && tally.queued == 0)
            .await;
        assert_eq!((tally.completed, tally.failed, tally.total), (1, 1, 2));
        h.reporter.agent_end();
        let kept = lock(&h.last_status).clone().expect("still shown");
        assert_eq!(status(&kept), tally);
        h.reporter.user_input();
        assert_eq!(*lock(&h.last_status), None);
    }

    /// §1.6 test 3.
    #[tokio::test]
    async fn clean_window_clears_when_the_turn_ends() {
        let mut h = harness();
        h.start("A", "quick", true);
        h.status_where(|tally| tally.completed == 1 && tally.running == 0)
            .await;
        h.reporter.agent_end();
        assert_eq!(*lock(&h.last_status), None);
    }

    /// §1.6 test 4.
    #[tokio::test]
    async fn new_task_after_a_settled_window_starts_a_new_window() {
        let mut h = harness();
        h.start("A", "quick", true);
        h.status_where(|tally| tally.completed == 1 && tally.running == 0)
            .await;
        h.start("B", "hold b", true);
        let tally = h.status_where(|tally| tally.running == 1).await;
        assert_eq!(tally.total, 1, "{tally:?}");
        h.runner.release.add_permits(1);
    }

    /// §1.6 test 5 and §3.4 test 4.
    #[tokio::test]
    async fn foreground_tasks_are_not_reported() {
        let mut h = harness();
        let record = h.start("A", "quick", false);
        h.manager
            .wait(&record.id, Some(LIMIT))
            .await
            .expect("record");
        h.reporter.refresh(false);
        assert_eq!(*lock(&h.status_calls), 0);
        while let Ok(payload) = h.wake.try_recv() {
            assert_eq!(payload["activeCount"], 0, "{payload}");
        }
    }

    /// §1.6 test 6 (task side) and §3.4 test 5 (task side): workflow nodes belong to `omo-dag`.
    #[tokio::test]
    async fn workflow_nodes_are_left_to_the_run() {
        let h = harness();
        let mut node: TaskRecord = crate::record::sample("wf-a");
        node.status = TaskStatus::Completed;
        node.background = true;
        node.owner_session = Some(SESSION.to_owned());
        node.owner_kind = Some(OwnerKind::Workflow);
        let mut member = node.clone();
        member.id = "crew-a".into();
        member.owner_kind = Some(OwnerKind::Team);
        h.manager.state().save(&node).expect("save");
        h.manager.state().save(&member).expect("save");
        let snapshot = task_snapshot(&h.manager, SESSION);
        let ids: Vec<&str> = snapshot.units.iter().map(|unit| unit.id.as_str()).collect();
        assert_eq!(ids, ["crew-a"]);
    }

    /// §1.6 test 8.
    #[test]
    fn only_the_tui_publishes_the_footer_value() {
        assert!(publishes_status(ExtensionMode::Tui));
        for mode in [
            ExtensionMode::Print,
            ExtensionMode::Rpc,
            ExtensionMode::Json,
        ] {
            assert!(!publishes_status(mode), "{mode:?}");
        }
    }

    /// §3.4 tests 1 and 2: one waiting child, then a drain after its result went out.
    #[tokio::test]
    async fn wake_source_drains_after_the_result_is_delivered() {
        let mut h = harness();
        let record = h.start("A", "hold a", true);
        let waiting = h.wake_where(|payload| payload["activeCount"] == 1).await;
        assert_eq!(waiting["source"], TASK_WAKE_SOURCE);
        assert_eq!(waiting["kind"], "children");
        assert_eq!(waiting["items"][0]["id"], record.id.as_str());
        assert_eq!(waiting["items"][0]["description"], "A");
        h.runner.release.add_permits(1);
        h.wake_where(|payload| payload["activeCount"] == 0).await;
        let order = lock(&h.order).clone();
        let busy = order.iter().position(|e| e == "wake:1").expect("wake:1");
        let delivered = order
            .iter()
            .position(|e| e == &format!("delivered:{}", record.id))
            .expect("delivered");
        let drained = busy
            + order[busy..]
                .iter()
                .position(|e| e == "wake:0")
                .expect("wake:0");
        assert!(delivered < drained, "{order:?}");
    }

    /// `awaitedCount`: a print run stays up for a background task until its result went out, hears
    /// of each turn the child takes, and is not kept up by a held session.
    #[tokio::test]
    async fn a_print_run_awaits_background_tasks_until_their_result_is_delivered() {
        let mut h = harness();
        let record = h.start("A", "hold a", true);
        h.wake_where(|payload| payload["awaitedCount"] == 1).await;
        // The run resets the counters when it starts, so the progress comes after that.
        h.status_where(|tally| tally.running == 1).await;
        h.manager
            .update(&record.id, |stored| stored.turns = Some(1))
            .expect("progress");
        h.wake_where(|payload| payload["awaitedCount"] == 1).await;
        h.manager.hold(1);
        let held = h.wake_where(|payload| payload["awaitedCount"] == 0).await;
        assert_eq!(held["activeCount"], 1);
        assert!(h.manager.release(1));
        h.wake_where(|payload| payload["awaitedCount"] == 1).await;
        h.runner.release.add_permits(1);
        let drained = h.wake_where(|payload| payload["awaitedCount"] == 0).await;
        assert_eq!(drained["activeCount"], 0);
        assert!(
            lock(&h.order).contains(&format!("delivered:{}", record.id)),
            "drained before the result went out"
        );
    }

    /// §3.4 test 3 (task side) and the shutdown rule.
    #[tokio::test]
    async fn requests_are_answered_and_shutdown_reports_zero() {
        let events = EventBus::default();
        let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
        let sink = Arc::clone(&seen);
        let _listen = events.on(
            WAKE_SOURCE_STATE_EVENT,
            Arc::new(move |payload: &Value| lock(&sink).push(payload.clone())),
        );
        let dir = tempfile::tempdir().expect("tmp");
        let runner = Arc::new(GateRunner {
            release: tokio::sync::Semaphore::new(0),
        });
        let reporter = ActivityReporter::new(
            TASK_STATUS_KEY,
            TASK_WAKE_SOURCE,
            Arc::new(TaskActivity::new(scope(dir.path(), &runner))),
            bus_wake_sink(events.clone()),
        );
        let _answers = answer_requests(&events, &reporter);
        reporter.start(SESSION, None);
        assert_eq!(lock(&seen).len(), 1, "session start reports even when idle");
        lock(&seen).clear();
        events.emit(WAKE_SOURCE_STATE_REQUEST, &json!({}));
        let answered = lock(&seen).clone();
        assert_eq!(answered.len(), 1, "{answered:?}");
        assert_eq!(answered[0]["source"], TASK_WAKE_SOURCE);
        assert_eq!(answered[0]["activeCount"], 0);
        lock(&seen).clear();
        reporter.stop();
        let stopped = lock(&seen).clone();
        assert_eq!(stopped.len(), 1, "{stopped:?}");
        assert_eq!(stopped[0]["activeCount"], 0);
    }

    /// task-integration.md §6.2 test 6: the active tasks of a held session count as paused.
    #[test]
    fn held_tasks_count_as_paused() {
        let running = task_counts(TaskStatus::Running, true);
        assert_eq!((running.paused, running.running, running.total), (1, 0, 1));
        let queued = task_counts(TaskStatus::Queued, true);
        assert_eq!((queued.paused, queued.queued, queued.total), (1, 0, 1));
        assert_eq!(
            task_counts(TaskStatus::Completed, true),
            task_counts(TaskStatus::Completed, false)
        );
    }

    #[test]
    fn window_opens_counts_members_and_settles() {
        let unit = |id: &str, active: bool, counts: BackgroundTaskStatus| ActivityUnit {
            id: id.into(),
            active,
            counts,
        };
        let running = task_counts(TaskStatus::Running, false);
        let done = task_counts(TaskStatus::Completed, false);
        let mut window = StatusWindow::default();
        assert_eq!(window.update(&[unit("old", false, done)]), None);
        let tally = window
            .update(&[unit("old", false, done), unit("a", true, running)])
            .expect("open");
        assert_eq!((tally.running, tally.total), (1, 1));
        assert!(!window.settled());
        let tally = window
            .update(&[unit("old", false, done), unit("a", false, done)])
            .expect("settled tally");
        assert_eq!((tally.completed, tally.total), (1, 1));
        assert!(window.settled());
    }
}
