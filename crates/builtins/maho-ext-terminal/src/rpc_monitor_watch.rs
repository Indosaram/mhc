//! One rpc watch (senpi `rpc-monitor-watch.ts`): an observer per endpoint, joined again every 30 s
//! so hosts that start later are watched too, every delivered record turned into at most one line
//! (rendered, or folded into a coalescing window), and a checkpoint of what it last saw so a
//! restore can report what changed while nothing was watching.
use crate::rpc_monitor_coalesce::{RpcMonitorCoalescer, js_string};
use crate::rpc_monitor_observer::{RpcObserver, RpcObserverHandlers};
use crate::rpc_monitor_remote::{
    RpcRemoteCheckpoint, RpcRemoteFeed, RpcRemoteFeedHost, RpcRemoteFeedOptions,
};
use crate::rpc_monitor_render::{RpcMonitorRenderer, detached_label, session_key};
use crate::rpc_monitor_targets::{
    RpcEvents, RpcTarget, endpoint_sockets, matches_task, subscription_for, wants_record,
};
use crate::rpc_remote_source::{RpcRemoteTarget, SharedRpcRemoteSource, current_rpc_remote_source};
use maho_rpc::host_endpoints::{endpoint_kind_of_socket, endpoint_probe_timeout_ms};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};

pub const RPC_RESCAN_MS: u64 = 30_000;

/// One endpoint's host identity in a checkpoint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcHostIdentity {
    pub instance_id: String,
    pub generation: String,
}

/// What a restore compares against: each endpoint's host identity and each session's last status
/// (upstream `RpcMonitorCheckpoint`, persisted as the manifest's `rpcCheckpoint`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcMonitorCheckpoint {
    pub hosts: BTreeMap<String, RpcHostIdentity>,
    pub statuses: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<RpcRemoteCheckpoint>,
}

pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;
/// Where to look for endpoints (upstream `RpcWatchOptions.endpoints`).
pub type EndpointLister = Arc<dyn Fn() -> BoxFuture<Vec<String>> + Send + Sync>;
/// How an endpoint is observed: `openRpcObserver` in production (the upstream module seam its
/// lifecycle test mocks).
pub type ObserverOpener = Arc<
    dyn Fn(String, Value, RpcObserverHandlers) -> BoxFuture<std::io::Result<RpcObserver>>
        + Send
        + Sync,
>;
pub type LineSink = Arc<dyn Fn(String) + Send + Sync>;
pub type CheckpointSink = Arc<dyn Fn(RpcMonitorCheckpoint) + Send + Sync>;
pub type EndedSink = Arc<dyn Fn(String) + Send + Sync>;

/// Upstream `RpcWatchOptions`.
pub struct RpcWatchOptions {
    pub agent_dir: std::path::PathBuf,
    pub target: RpcTarget,
    pub events: RpcEvents,
    pub exclude: Vec<String>,
    /// Defaults to every endpoint registered under `agent_dir`.
    pub endpoints: Option<EndpointLister>,
    /// Every line this watch reports.
    pub line: LineSink,
    /// The watch's view changed (a host joined, a status moved): persist it.
    pub checkpoint: Option<CheckpointSink>,
    /// Defaults to `open_rpc_observer`.
    pub opener: Option<ObserverOpener>,
    /// Remote source override (tests); defaults to `current_rpc_remote_source()`.
    pub remote_source: Option<SharedRpcRemoteSource>,
    /// Saved checkpoint on restore: remote targets resume from its cursor.
    pub restored_from: Option<RpcMonitorCheckpoint>,
    /// Remote target's access ended for good: settle monitor with this summary.
    pub ended: Option<EndedSink>,
}

type Close = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct WatchState {
    observers: HashMap<String, (u64, Close)>,
    /// Upstream `#hosts` Map: insertion order drives `diffSince`.
    hosts: indexmap::IndexMap<String, RpcHostIdentity>,
    renderer: RpcMonitorRenderer,
    task_sessions: HashSet<String>,
    /// Endpoints already reported as not watched; an endpoint that answers leaves the set.
    unwatched: HashSet<String>,
    rescan: Option<tokio::task::JoinHandle<()>>,
    remote: Option<RpcRemoteFeed>,
    stopped: bool,
    next_token: u64,
}

/// An endpoint that could not be observed.
struct OpenFailure {
    socket: String,
    /// Names the endpoint and what went wrong.
    reason: String,
    /// Nothing serves the endpoint: the ordinary state of a directory whose host has exited.
    absent: bool,
}

/// What one pass over the endpoints found.
#[derive(Default)]
struct Joined {
    rows: Vec<String>,
    /// Some endpoint took the subscription, whether or not a session matched.
    answered: bool,
    failures: Vec<OpenFailure>,
}

/// How many endpoints a refusal names.
const NAMED_FAILURES: usize = 3;

struct WatchInner {
    options: RpcWatchOptions,
    state: Mutex<WatchState>,
    coalescer: RpcMonitorCoalescer,
}

/// Upstream `RpcMonitorWatch`. Cloning shares the watch.
#[derive(Clone)]
pub struct RpcMonitorWatch {
    inner: Arc<WatchInner>,
}

fn default_opener() -> ObserverOpener {
    Arc::new(
        |socket: String,
         subscription: Value,
         handlers: RpcObserverHandlers|
         -> BoxFuture<std::io::Result<RpcObserver>> {
            Box::pin(async move {
                crate::rpc_monitor_observer::open_rpc_observer(
                    &socket,
                    &subscription,
                    handlers,
                    None,
                )
                .await
            })
        },
    )
}

impl WatchInner {
    fn state(&self) -> std::sync::MutexGuard<'_, WatchState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn checkpoint(&self) -> RpcMonitorCheckpoint {
        let state = self.state();
        RpcMonitorCheckpoint {
            hosts: state.hosts.clone().into_iter().collect(),
            statuses: state.renderer.statuses(),
            remote: state.remote.as_ref().map(RpcRemoteFeed::checkpoint),
        }
    }

    fn emit_checkpoint(&self) {
        if let Some(sink) = &self.options.checkpoint {
            sink(self.checkpoint());
        }
    }

    async fn join(self: Arc<Self>) -> Joined {
        let sockets = match &self.options.endpoints {
            Some(list) => list().await,
            None => endpoint_sockets(&self.options.agent_dir),
        };
        let fresh: Vec<String> = {
            let state = self.state();
            sockets
                .into_iter()
                .filter(|socket| !state.observers.contains_key(socket))
                .collect()
        };
        let tasks: Vec<_> = fresh
            .into_iter()
            .map(|socket| (socket.clone(), tokio::spawn(self.clone().observe(socket))))
            .collect();
        let mut joined = Joined::default();
        for (socket, task) in tasks {
            let observed = task.await.unwrap_or_else(|error| {
                Err(OpenFailure {
                    reason: format!("{socket}: {error}"),
                    socket: socket.clone(),
                    absent: false,
                })
            });
            match observed {
                Ok(rows) => {
                    joined.rows.extend(rows);
                    joined.answered = true;
                    self.state().unwatched.remove(&socket);
                }
                Err(failure) => joined.failures.push(failure),
            }
        }
        joined
    }

    /// Why a first join that reached nothing must fail instead of reporting a started watch. An id
    /// names one session, so any endpoint that did not answer may be the one holding it; the other
    /// targets also cover hosts that start later, so endpoints nothing serves do not count.
    fn refusal(&self, joined: &Joined) -> Option<String> {
        let (named, target) = match &self.options.target {
            RpcTarget::Id { id } => (true, format!("session {id}")),
            RpcTarget::Task { task_id } => (false, format!("task {task_id}")),
            RpcTarget::Children { .. } => (false, "children".to_owned()),
            RpcTarget::All | RpcTarget::Remote { .. } => (false, "any session".to_owned()),
        };
        let reached = if named {
            !joined.rows.is_empty()
        } else {
            joined.answered
        };
        if reached {
            return None;
        }
        let (absent, refused): (Vec<_>, Vec<_>) =
            joined.failures.iter().partition(|failure| failure.absent);
        let failures: Vec<&str> = refused
            .into_iter()
            .chain(absent.into_iter().filter(|_| named))
            .map(|failure| failure.reason.as_str())
            .collect();
        if failures.is_empty() {
            return None;
        }
        let shown = failures.len().min(NAMED_FAILURES);
        let more = match failures.len() - shown {
            0 => String::new(),
            more => format!("; and {more} more"),
        };
        Some(format!(
            "Could not watch {target}: {}{more}",
            failures[..shown].join("; ")
        ))
    }

    /// One line for every endpoint that is served but cannot be watched, once until it answers.
    fn newly_unwatched(&self, failures: Vec<OpenFailure>) -> Vec<String> {
        let mut state = self.state();
        // The one session an id names is being watched: the other endpoints do not matter.
        if state.stopped
            || (matches!(self.options.target, RpcTarget::Id { .. }) && !state.observers.is_empty())
        {
            return vec![];
        }
        failures
            .into_iter()
            .filter(|failure| !failure.absent && state.unwatched.insert(failure.socket.clone()))
            .map(|failure| format!("rpc host not watched: {}", failure.reason))
            .collect()
    }

    /// Ends an observer that never became part of the watch.
    fn abandon(&self, socket: &str, token: u64, close: &Close) {
        {
            let mut state = self.state();
            if state.observers.get(socket).map(|(own, _)| *own) == Some(token) {
                state.observers.remove(socket);
            }
        }
        close();
    }

    /// The matched sessions of one endpoint; none when the watch was stopped meanwhile.
    async fn observe(self: Arc<Self>, socket: String) -> Result<Vec<String>, OpenFailure> {
        let token = {
            let mut state = self.state();
            if state.stopped {
                return Ok(vec![]);
            }
            state.next_token += 1;
            state.next_token
        };
        let target = &self.options.target;
        let weak: Weak<Self> = Arc::downgrade(&self);
        let handlers = {
            let (record_watch, record_socket) = (weak.clone(), socket.clone());
            let (closed_watch, closed_socket) = (weak.clone(), socket.clone());
            let batch_watch = weak.clone();
            RpcObserverHandlers {
                record: Box::new(move |record| {
                    if let Some(watch) = record_watch.upgrade() {
                        watch.record(&record_socket, &record);
                    }
                }),
                closed: Box::new(move |_| {
                    if let Some(watch) = closed_watch.upgrade() {
                        watch.lost(&closed_socket, token);
                    }
                }),
                batch_end: Box::new(move || {
                    if let Some(watch) = batch_watch.upgrade() {
                        watch.state().renderer.end_batch();
                    }
                }),
            }
        };
        let opener = self.options.opener.clone().unwrap_or_else(default_opener);
        let subscription = subscription_for(target, &self.options.events);
        let observer = opener(socket.clone(), subscription, handlers)
            .await
            .map_err(|error| OpenFailure {
                socket: socket.clone(),
                reason: format!("{socket}: {error}"),
                absent: matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ),
            })?;
        let (subscribed, close) = observer.into_parts();
        let close: Close = Arc::from(close);
        // A stop that landed while this observer was connecting has already closed every other one.
        {
            let mut state = self.state();
            if !state.stopped {
                state
                    .observers
                    .insert(socket.clone(), (token, close.clone()));
            }
        }
        if self.state().stopped {
            close();
            return Ok(vec![]);
        }
        let failed = |reason: String| OpenFailure {
            socket: socket.clone(),
            reason,
            absent: false,
        };
        // A connected host that never answers (hung, suspended) must not hold the caller.
        let limit = endpoint_probe_timeout_ms(
            endpoint_kind_of_socket(&socket, &self.options.agent_dir),
            None,
        );
        let answer =
            match tokio::time::timeout(std::time::Duration::from_millis(limit), subscribed).await {
                Ok(Ok(answer)) => answer.map_err(failed),
                Ok(Err(_)) => Err(failed(format!("{socket}: connection closed"))),
                Err(_) => Err(failed(format!("{socket}: no answer within {limit} ms"))),
            };
        if self.state().stopped {
            close();
            return Ok(vec![]);
        }
        let answer = match answer {
            Ok(answer) => answer,
            Err(failure) => {
                self.abandon(&socket, token, &close);
                return Err(failure);
            }
        };
        let Some(data) = answer.get("data").filter(|data| !data.is_null()) else {
            self.abandon(&socket, token, &close);
            return Err(failed(format!(
                "{socket}: the host answered without its sessions"
            )));
        };
        let rows = {
            let mut state = self.state();
            // `lost` ran between the answer and here, when there was nothing to report yet.
            if !state.stopped && state.observers.get(&socket).map(|(own, _)| *own) != Some(token) {
                return Err(failed(format!("{socket}: connection closed")));
            }
            state.hosts.insert(
                socket.clone(),
                RpcHostIdentity {
                    instance_id: js_string(data.get("hostInstanceId")),
                    generation: js_string(data.get("hostGeneration")),
                },
            );
            let matched: Vec<Value> = data
                .get("snapshot")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|row| matches_task(target, row))
                .cloned()
                .collect();
            for row in &matched {
                state.task_sessions.insert(session_key(&socket, row));
            }
            // An explicit id names one session: an endpoint whose snapshot did not match it is
            // dropped. A Task target filters rows and stays subscribed after an empty snapshot.
            if matches!(target, RpcTarget::Id { .. }) && matched.is_empty() {
                state.observers.remove(&socket);
                drop(state);
                close();
                return Ok(vec![]);
            }
            state.renderer.seed(&socket, &matched)
        };
        self.emit_checkpoint();
        Ok(rows)
    }

    /// An endpoint's connection ended: say so once, and forget what it reported until it is joined again.
    fn lost(&self, socket: &str, token: u64) {
        let line = {
            let mut state = self.state();
            if state.observers.get(socket).map(|(own, _)| *own) != Some(token) {
                return;
            }
            state.observers.remove(socket);
            if state.stopped {
                return;
            }
            let forgotten = state.renderer.forget_socket(socket);
            let prefix = format!("{socket}#");
            state.task_sessions.retain(|key| !key.starts_with(&prefix));
            if state.hosts.shift_remove(socket).is_none() && forgotten == 0 {
                return;
            }
            format!(
                "rpc host {socket} gone ({forgotten} session{} no longer watched)",
                if forgotten == 1 { "" } else { "s" }
            )
        };
        (self.options.line)(line);
        self.emit_checkpoint();
    }

    fn record(self: &Arc<Self>, socket: &str, record: &Value) {
        let kind = js_string(record.get("type"));
        if !wants_record(&self.options.events, &self.options.exclude, &kind) {
            return;
        }
        let key = session_key(socket, record);
        {
            let mut state = self.state();
            if state.stopped {
                return;
            }
            if let RpcTarget::Task { .. } = self.options.target {
                if matches_task(&self.options.target, record) {
                    state.task_sessions.insert(key.clone());
                }
                if !state.task_sessions.contains(&key) {
                    return;
                }
            }
        }
        let label = {
            let (watch, socket, record) = (Arc::downgrade(self), socket.to_owned(), record.clone());
            move || {
                watch.upgrade().map_or_else(String::new, |watch| {
                    let mut state = watch.state();
                    let label = state.renderer.label(&socket, &record);
                    // The flush is its own batch (upstream's microtask clear after the timer).
                    state.renderer.end_batch();
                    label
                })
            }
        };
        if self.coalescer.accept(&key, label, record) {
            return;
        }
        let Some(line) = self.state().renderer.render(socket, record) else {
            return;
        };
        (self.options.line)(line);
        if kind == "session_status" {
            self.emit_checkpoint();
        }
    }
}

impl RpcRemoteFeedHost for WatchInner {
    fn seed(&self, device: &str, rows: &[Value]) -> Vec<String> {
        self.state().renderer.seed(device, rows)
    }

    fn forget_socket(&self, device: &str) {
        self.state().renderer.forget_socket(device);
    }

    fn statuses(&self) -> BTreeMap<String, String> {
        self.state().renderer.statuses()
    }

    fn host_identity(&self, device: &str) -> Option<RpcHostIdentity> {
        self.state().hosts.get(device).cloned()
    }

    fn set_host_identity(&self, device: &str, identity: RpcHostIdentity) {
        self.state().hosts.insert(device.to_owned(), identity);
    }

    fn record(&self, socket: &str, record: &Value) {
        // Call WatchInner::record via Arc if possible; since RpcRemoteFeedHost only sees &self,
        // store no extra Arc — Wait: WatchInner::record takes Arc<Self> only to capture Weak for coalescer!
        // Let's handle coalescer-free or direct render/line here? Wait: let's check how WatchInner::record uses Arc<Self>.
        let kind = js_string(record.get("type"));
        if !wants_record(&self.options.events, &self.options.exclude, &kind) {
            return;
        }
        let key = session_key(socket, record);
        {
            let state = self.state();
            if state.stopped {
                return;
            }
        }
        let label = {
            let mut state = self.state();
            let label = state.renderer.label(socket, record);
            state.renderer.end_batch();
            label
        };
        if self.coalescer.accept(&key, move || label.clone(), record) {
            return;
        }
        let Some(line) = self.state().renderer.render(socket, record) else {
            return;
        };
        (self.options.line)(line);
        if kind == "session_status" {
            self.emit_checkpoint();
        }
    }

    fn line(&self, line: String) {
        (self.options.line)(line);
    }

    fn checkpoint(&self) {
        self.emit_checkpoint();
    }

    fn ended(&self, summary: String) {
        if let Some(ended) = &self.options.ended {
            ended(summary);
        }
    }
}

impl RpcMonitorWatch {
    pub fn new(options: RpcWatchOptions) -> Self {
        let line = options.line.clone();
        Self {
            inner: Arc::new(WatchInner {
                options,
                state: Mutex::default(),
                coalescer: RpcMonitorCoalescer::new(move |text| line(text)),
            }),
        }
    }

    /// Joins every endpoint now; resolves to the arm-time RESULT rows (one per matched session, then
    /// one per endpoint that is served but cannot be watched), then rejoins every `RPC_RESCAN_MS`.
    /// Fails when nothing can be watched because of an endpoint that did not answer.
    /// Remote targets open the registered `RpcRemoteSource` instead.
    pub async fn start(&self) -> Result<Vec<String>, String> {
        self.open(false).await
    }

    /// `start` for a watch that a restore brings back: an endpoint that does not answer yet is a
    /// line, never the end of the watch.
    pub async fn restart(&self) -> Result<Vec<String>, String> {
        self.open(true).await
    }

    async fn open(&self, restored: bool) -> Result<Vec<String>, String> {
        if let RpcTarget::Remote { device, session } = &self.inner.options.target {
            let source = self
                .inner
                .options
                .remote_source
                .clone()
                .or_else(current_rpc_remote_source)
                .ok_or_else(|| {
                    "remote targets need the omo remote surface; no remote source is registered"
                        .to_owned()
                })?;
            let feed = RpcRemoteFeed::new(
                RpcRemoteTarget {
                    device: device.clone(),
                    session: session.clone(),
                },
                RpcRemoteFeedOptions {
                    events: self.inner.options.events.clone(),
                    exclude: self.inner.options.exclude.clone(),
                    source,
                    saved: self
                        .inner
                        .options
                        .restored_from
                        .as_ref()
                        .and_then(|cp| cp.remote.clone()),
                },
                self.inner.clone(),
            );
            {
                let mut state = self.inner.state();
                if state.stopped {
                    feed.stop();
                    return Ok(vec![]);
                }
                state.remote = Some(feed.clone());
            }
            return feed.start().await;
        }
        let joined = self.inner.clone().join().await;
        if self.inner.state().stopped {
            return Ok(joined.rows);
        }
        if !restored && let Some(refusal) = self.inner.refusal(&joined) {
            return Err(refusal);
        }
        let mut rows = joined.rows;
        let unwatched = self.inner.newly_unwatched(joined.failures);
        if restored {
            for line in unwatched {
                (self.inner.options.line)(line);
            }
        } else {
            rows.extend(unwatched);
        }
        let weak = Arc::downgrade(&self.inner);
        let rescan = tokio::spawn(async move {
            let period = std::time::Duration::from_millis(RPC_RESCAN_MS);
            let mut interval =
                tokio::time::interval_at(tokio::time::Instant::now() + period, period);
            loop {
                interval.tick().await;
                let Some(watch) = weak.upgrade() else {
                    return;
                };
                let joined = watch.clone().join().await;
                for line in watch.newly_unwatched(joined.failures) {
                    (watch.options.line)(line);
                }
            }
        });
        let mut state = self.inner.state();
        if state.stopped {
            rescan.abort();
        } else {
            state.rescan = Some(rescan);
        }
        Ok(rows)
    }

    /// The current checkpoint: host identities and last statuses.
    pub fn checkpoint(&self) -> RpcMonitorCheckpoint {
        self.inner.checkpoint()
    }

    /// Lines for what changed between a saved checkpoint and what this watch sees now.
    pub fn diff_since(&self, saved: &RpcMonitorCheckpoint) -> Vec<String> {
        let state = self.inner.state();
        let mut lines = Vec::new();
        for (socket, host) in &state.hosts {
            // seq restarts with a generation, so only the generation says the host restarted.
            if let Some(before) = saved.hosts.get(socket)
                && before.generation != host.generation
            {
                lines.push(format!(
                    "rpc host {socket} restarted (generation {} -> {})",
                    before.generation, host.generation
                ));
            }
        }
        let now = state.renderer.statuses();
        let children = matches!(self.inner.options.target, RpcTarget::Children { .. });
        for (key, status) in &saved.statuses {
            let socket = match key.rfind('#') {
                Some(index) => &key[..index],
                // `lastIndexOf` -1: the socket drops its last character.
                None => key
                    .char_indices()
                    .last()
                    .map_or("", |(index, _)| &key[..index]),
            };
            let label = detached_label(key);
            // Only a host that answered can say a session is gone; otherwise it may be alive but
            // unreachable or no longer matched by the re-resolved target.
            let answered = state.hosts.contains_key(socket);
            match now.get(key) {
                None if answered && !children => {
                    lines.push(format!("rpc {label} closed (gone while detached)"))
                }
                None if answered => lines.push(format!(
                    "rpc {label} no longer listed (closed or no longer a child while detached)"
                )),
                None => lines.push(format!("rpc {label} unreachable (its host did not answer)")),
                Some(current) if current != status => lines.push(format!(
                    "rpc {label} status {status} -> {current} (changed while detached)"
                )),
                Some(_) => {}
            }
        }
        let remote = state.remote.clone();
        drop(state);
        if let Some(remote) = remote {
            lines.extend(remote.diff_settled(saved.remote.as_ref()));
        }
        lines
    }

    pub fn stop(&self) {
        let (observers, remote) = {
            let mut state = self.inner.state();
            state.stopped = true;
            if let Some(rescan) = state.rescan.take() {
                rescan.abort();
            }
            let observers: Vec<Close> = state
                .observers
                .drain()
                .map(|(_, (_, close))| close)
                .collect();
            (observers, state.remote.take())
        };
        self.inner.coalescer.dispose();
        if let Some(remote) = remote {
            remote.stop();
        }
        for close in observers {
            close();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Opened {
        closed: Arc<AtomicBool>,
        handlers: RpcObserverHandlers,
    }
    /// The lifecycle test's mocked `openRpcObserver`: each open waits for `release`, then answers
    /// one busy session.
    #[derive(Clone, Default)]
    struct Mock {
        opened: Arc<Mutex<Vec<Opened>>>,
        release: Arc<tokio::sync::Notify>,
        entered: Arc<tokio::sync::Notify>,
    }
    impl Mock {
        fn opener(&self) -> ObserverOpener {
            let mock = self.clone();
            Arc::new(
                move |_socket: String,
                      _subscription: Value,
                      handlers: RpcObserverHandlers|
                      -> BoxFuture<std::io::Result<RpcObserver>> {
                    let mock = mock.clone();
                    Box::pin(async move {
                        mock.entered.notify_one();
                        mock.release.notified().await;
                        let closed = Arc::new(AtomicBool::new(false));
                        mock.opened.lock().unwrap().push(Opened {
                            closed: closed.clone(),
                            handlers,
                        });
                        let (tx, rx) = tokio::sync::oneshot::channel();
                        let _ = tx.send(Ok(json!({"type":"response","success":true,"data":{
                        "hostInstanceId":"i-1","hostGeneration":"1",
                        "snapshot":[{"sessionId":"s1","status":"busy","attachments":1}]}})));
                        Ok(RpcObserver::new(rx, move || {
                            closed.store(true, Ordering::SeqCst)
                        }))
                    })
                },
            )
        }
    }

    fn watch(mock: &Mock, lines: &Arc<Mutex<Vec<String>>>, target: RpcTarget) -> RpcMonitorWatch {
        let sink = lines.clone();
        RpcMonitorWatch::new(RpcWatchOptions {
            agent_dir: "/tmp".into(),
            target,
            events: RpcEvents::Kinds(vec!["session_status".into()]),
            exclude: vec![],
            endpoints: Some(Arc::new(|| -> BoxFuture<Vec<String>> {
                Box::pin(async { vec!["/tmp/h.sock".to_owned()] })
            })),
            line: Arc::new(move |line| sink.lock().unwrap().push(line)),
            checkpoint: None,
            opener: Some(mock.opener()),
            remote_source: None,
            restored_from: None,
            ended: None,
        })
    }

    #[tokio::test]
    async fn closes_an_observer_that_finished_connecting_after_the_watch_was_stopped() {
        let (mock, lines) = (Mock::default(), Arc::default());
        let subject = watch(&mock, &lines, RpcTarget::All);
        let started = tokio::spawn({
            let subject = subject.clone();
            async move { subject.start().await.unwrap() }
        });
        mock.entered.notified().await;
        subject.stop();
        mock.release.notify_one();
        assert!(started.await.unwrap().is_empty());
        let opened = mock.opened.lock().unwrap();
        assert_eq!(opened.len(), 1);
        assert!(opened[0].closed.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn reports_an_endpoint_whose_connection_ended_once_and_forgets_its_sessions() {
        let (mock, lines) = (Mock::default(), Arc::<Mutex<Vec<String>>>::default());
        let subject = watch(&mock, &lines, RpcTarget::All);
        mock.release.notify_one();
        assert_eq!(subject.start().await.unwrap().len(), 1);
        {
            let opened = mock.opened.lock().unwrap();
            (opened[0].handlers.closed)("host gone".into());
            (opened[0].handlers.closed)("host gone".into());
        }
        let gone: Vec<String> = lines
            .lock()
            .unwrap()
            .iter()
            .filter(|line| line.starts_with("rpc host /tmp/h.sock gone"))
            .cloned()
            .collect();
        assert_eq!(
            gone,
            vec!["rpc host /tmp/h.sock gone (1 session no longer watched)"]
        );
        assert_eq!(subject.checkpoint(), RpcMonitorCheckpoint::default());
        subject.stop();
    }

    type OpenScript = Arc<dyn Fn(&str) -> std::io::Result<Value> + Send + Sync>;
    /// A watch over `sockets` whose observers answer (or fail to open) as `script` says; its lines
    /// and every open arrive on the channels.
    fn scripted(
        target: RpcTarget,
        sockets: &Arc<Mutex<Vec<&'static str>>>,
        script: OpenScript,
    ) -> (
        RpcMonitorWatch,
        tokio::sync::mpsc::UnboundedReceiver<String>,
        tokio::sync::mpsc::UnboundedReceiver<String>,
    ) {
        let (line_tx, line_rx) = tokio::sync::mpsc::unbounded_channel();
        let (open_tx, open_rx) = tokio::sync::mpsc::unbounded_channel();
        let sockets = sockets.clone();
        let subject = RpcMonitorWatch::new(RpcWatchOptions {
            agent_dir: "/tmp".into(),
            target,
            events: RpcEvents::Kinds(vec!["session_status".into()]),
            exclude: vec![],
            endpoints: Some(Arc::new(move || -> BoxFuture<Vec<String>> {
                let listed = sockets
                    .lock()
                    .expect("sockets")
                    .iter()
                    .map(|socket| (*socket).to_owned())
                    .collect();
                Box::pin(async move { listed })
            })),
            line: Arc::new(move |line| {
                let _ = line_tx.send(line);
            }),
            checkpoint: None,
            opener: Some(Arc::new(
                move |socket: String,
                      _subscription: Value,
                      _handlers: RpcObserverHandlers|
                      -> BoxFuture<std::io::Result<RpcObserver>> {
                    let answer = script(&socket);
                    let _ = open_tx.send(socket);
                    Box::pin(async move {
                        let (tx, rx) = tokio::sync::oneshot::channel();
                        let _ = tx.send(Ok(answer?));
                        Ok(RpcObserver::new(rx, || {}))
                    })
                },
            )),
            remote_source: None,
            restored_from: None,
            ended: None,
        });
        (subject, line_rx, open_rx)
    }
    fn one_busy_session() -> Value {
        json!({"data":{"hostInstanceId":"i","hostGeneration":"1",
            "snapshot":[{"sessionId":"s1","status":"busy"}]}})
    }
    fn id(id: &str) -> RpcTarget {
        RpcTarget::Id { id: id.to_owned() }
    }

    /// Nothing could be watched: the start fails with the reason. A leftover endpoint nothing serves
    /// blocks only a target that names one session.
    #[tokio::test]
    async fn a_first_open_that_fails_fails_the_start() {
        let sockets = Arc::new(Mutex::new(vec!["/tmp/h.sock"]));
        let refused: OpenScript = Arc::new(|_: &str| Err(std::io::Error::other("secret refused")));
        let absent: OpenScript = Arc::new(|_: &str| Err(std::io::ErrorKind::NotFound.into()));
        let absent_text = std::io::Error::from(std::io::ErrorKind::NotFound);
        for (target, script, expected) in [
            (
                id("abc"),
                &refused,
                Err("Could not watch session abc: /tmp/h.sock: secret refused".to_owned()),
            ),
            (
                RpcTarget::All,
                &refused,
                Err("Could not watch any session: /tmp/h.sock: secret refused".to_owned()),
            ),
            (
                id("abc"),
                &absent,
                Err(format!(
                    "Could not watch session abc: /tmp/h.sock: {absent_text}"
                )),
            ),
            (RpcTarget::All, &absent, Ok(vec![])),
        ] {
            let (subject, ..) = scripted(target, &sockets, script.clone());
            assert_eq!(subject.start().await, expected);
            subject.stop();
        }
    }

    #[tokio::test]
    async fn a_refusal_names_a_few_endpoints_and_a_found_id_ignores_the_others() {
        let sockets = Arc::new(Mutex::new(vec![
            "/gone", "/bad1", "/bad2", "/bad3", "/s1.sock",
        ]));
        let script: OpenScript = Arc::new(|socket: &str| match socket {
            "/s1.sock" => Ok(one_busy_session()),
            "/gone" => Err(std::io::ErrorKind::NotFound.into()),
            _ => Err(std::io::Error::other("no")),
        });
        let (found, ..) = scripted(id("s1"), &sockets, script.clone());
        assert_eq!(found.start().await, Ok(vec!["s1 busy (0 attached)".into()]));
        found.stop();
        sockets.lock().unwrap().pop();
        let (lost, ..) = scripted(id("s1"), &sockets, script);
        assert_eq!(
            lost.start().await,
            Err("Could not watch session s1: /bad1: no; /bad2: no; /bad3: no; and 1 more".into())
        );
        lost.stop();
    }

    /// Beside an endpoint that answers, one that refuses is part of the arm-time answer; one that
    /// appears later is one line, however often the rescan meets it.
    #[tokio::test(start_paused = true)]
    async fn an_endpoint_that_cannot_be_watched_is_reported_once() {
        let sockets = Arc::new(Mutex::new(vec!["/good", "/bad"]));
        let script: OpenScript = Arc::new(|socket: &str| match socket {
            "/good" => Ok(one_busy_session()),
            _ => Err(std::io::Error::other("secret refused")),
        });
        let (subject, mut lines, mut opens) = scripted(RpcTarget::All, &sockets, script);
        assert_eq!(
            subject.start().await.unwrap(),
            vec![
                "s1 busy (0 attached)",
                "rpc host not watched: /bad: secret refused"
            ]
        );
        sockets.lock().unwrap().push("/late");
        assert_eq!(
            lines.recv().await.as_deref(),
            Some("rpc host not watched: /late: secret refused")
        );
        // The third open of the late endpoint starts after the second one was fully handled.
        let mut late = 0;
        while late < 3 {
            late += usize::from(opens.recv().await.expect("rescan") == "/late");
        }
        assert!(lines.try_recv().is_err());
        subject.stop();
    }

    /// A refused subscription and a connected host that never answers both fail the start and close
    /// the connection.
    #[tokio::test(start_paused = true)]
    async fn a_subscription_without_an_answer_fails_the_start_and_closes_the_connection() {
        for (refusal, expected) in [
            (
                Some("rpc monitor: /tmp/h.sock refused the subscription: nope"),
                "Could not watch any session: rpc monitor: /tmp/h.sock refused the subscription: nope",
            ),
            (
                None,
                "Could not watch any session: /tmp/h.sock: no answer within 10000 ms",
            ),
        ] {
            let closed = Arc::new(AtomicBool::new(false));
            let seen = closed.clone();
            let pending = Arc::new(Mutex::new(None));
            let mut subject = watch(&Mock::default(), &Arc::default(), RpcTarget::All);
            Arc::get_mut(&mut subject.inner)
                .expect("an unshared watch")
                .options
                .opener = Some(Arc::new(
                move |_socket: String,
                      _subscription: Value,
                      _handlers: RpcObserverHandlers|
                      -> BoxFuture<std::io::Result<RpcObserver>> {
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    match refusal {
                        Some(refusal) => {
                            let _ = tx.send(Err(refusal.to_owned()));
                        }
                        None => *pending.lock().unwrap() = Some(tx),
                    }
                    let closed = seen.clone();
                    Box::pin(async move {
                        Ok(RpcObserver::new(rx, move || {
                            closed.store(true, Ordering::SeqCst)
                        }))
                    })
                },
            ));
            assert_eq!(subject.start().await, Err(expected.to_owned()));
            assert!(closed.load(Ordering::SeqCst));
            subject.stop();
        }
    }

    /// The production opener over the platform's own transport (a named pipe on Windows): the start
    /// lists the session, one status change is one line, and a host that ends is one line.
    #[tokio::test]
    async fn a_status_change_over_the_real_transport_is_one_line() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("host.sock").to_str().unwrap().to_owned();
        #[cfg(unix)]
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        #[cfg(windows)]
        let (listener, secret) = {
            use maho_rpc::socket_transport::{
                create_socket_secret, resolve_socket_transport_address, socket_secret_path,
            };
            let secret_path = socket_secret_path(&socket).unwrap();
            let secret = create_socket_secret(std::path::Path::new(&secret_path)).unwrap();
            let address =
                resolve_socket_transport_address(&socket, "win32", Some(&secret)).unwrap();
            (
                maho_rpc::host_lifecycle::win32_pipe::create_first_instance(&address).unwrap(),
                secret,
            )
        };
        let (change, changed) = tokio::sync::oneshot::channel::<()>();
        let (finish, finished) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            #[cfg(unix)]
            let stream = listener.accept().await.unwrap().0;
            #[cfg(windows)]
            let stream = {
                listener.connect().await.unwrap();
                let mut stream = listener;
                maho_rpc::socket_transport::authenticate_socket(&mut stream, &secret)
                    .await
                    .unwrap();
                stream
            };
            let (read, mut write) = tokio::io::split(stream);
            let mut lines = tokio::io::BufReader::new(read).lines();
            loop {
                let request: Value =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                let subscribes = request["type"] == "subscribe_sessions";
                let data = if subscribes {
                    one_busy_session()["data"].clone()
                } else {
                    json!({})
                };
                let answer =
                    json!({"type":"response","id":request["id"],"success":true,"data":data});
                write
                    .write_all(format!("{answer}\n").as_bytes())
                    .await
                    .unwrap();
                if subscribes {
                    break;
                }
            }
            changed.await.unwrap();
            write
                .write_all(b"{\"type\":\"session_status\",\"sessionId\":\"s1\",\"status\":\"idle\",\"seq\":2}\n")
                .await
                .unwrap();
            finished.await.unwrap();
        });
        let (line_tx, mut line_rx) = tokio::sync::mpsc::unbounded_channel();
        let listed = socket.clone();
        let subject = RpcMonitorWatch::new(RpcWatchOptions {
            agent_dir: temp.path().into(),
            target: RpcTarget::All,
            events: RpcEvents::Kinds(vec!["session_status".into()]),
            exclude: vec![],
            endpoints: Some(Arc::new(move || -> BoxFuture<Vec<String>> {
                let listed = listed.clone();
                Box::pin(async move { vec![listed] })
            })),
            line: Arc::new(move |line| {
                let _ = line_tx.send(line);
            }),
            checkpoint: None,
            opener: None,
            remote_source: None,
            restored_from: None,
            ended: None,
        });
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            assert_eq!(subject.start().await.unwrap(), vec!["s1 busy (0 attached)"]);
            change.send(()).unwrap();
            assert_eq!(
                line_rx.recv().await.as_deref(),
                Some("rpc s1 (s1) status busy -> idle seq=2")
            );
            finish.send(()).unwrap();
            assert_eq!(
                line_rx.recv().await,
                Some(format!(
                    "rpc host {socket} gone (1 session no longer watched)"
                ))
            );
        })
        .await
        .expect("the status change and the end of the host arrive");
        server.await.unwrap();
        subject.stop();
        assert!(line_rx.try_recv().is_err());
    }

    /// The production opener against an endpoint nothing serves.
    #[tokio::test]
    async fn a_session_on_an_unreachable_endpoint_is_an_error() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("gone.sock").to_str().unwrap().to_owned();
        let listed = socket.clone();
        let mut subject = watch(&Mock::default(), &Arc::default(), id("abc"));
        let options = &mut Arc::get_mut(&mut subject.inner)
            .expect("an unshared watch")
            .options;
        options.opener = None;
        options.endpoints = Some(Arc::new(move || -> BoxFuture<Vec<String>> {
            let listed = listed.clone();
            Box::pin(async move { vec![listed] })
        }));
        let error = subject.start().await.unwrap_err();
        assert!(
            error.starts_with(&format!("Could not watch session abc: {socket}: ")),
            "{error}"
        );
        subject.stop();
    }

    #[tokio::test]
    async fn says_unreachable_not_closed_for_a_saved_session_whose_host_did_not_answer() {
        let subject = watch(&Mock::default(), &Arc::default(), RpcTarget::All);
        let saved: RpcMonitorCheckpoint = serde_json::from_value(json!({
            "hosts":{"/tmp/other.sock":{"instanceId":"i","generation":"1"}},
            "statuses":{"/tmp/other.sock#abcdef123":"busy"}}))
        .unwrap();
        assert_eq!(
            subject.diff_since(&saved),
            vec!["rpc abcdef12 unreachable (its host did not answer)"]
        );
    }

    /// A status record is one line and re-checkpoints; a restore diff names the moved status, the
    /// session gone from an answering host and the host's new generation.
    #[tokio::test]
    async fn a_status_line_checkpoints_and_a_restore_diff_names_what_changed() {
        let mock = Mock::default();
        let lines = Arc::<Mutex<Vec<String>>>::default();
        let checkpoints = Arc::<Mutex<Vec<RpcMonitorCheckpoint>>>::default();
        let sink = lines.clone();
        let saved_sink = checkpoints.clone();
        let subject = RpcMonitorWatch::new(RpcWatchOptions {
            agent_dir: "/tmp".into(),
            target: RpcTarget::All,
            events: RpcEvents::Kinds(vec!["session_status".into()]),
            exclude: vec![],
            endpoints: Some(Arc::new(|| -> BoxFuture<Vec<String>> {
                Box::pin(async { vec!["/tmp/h.sock".to_owned()] })
            })),
            line: Arc::new(move |line| sink.lock().unwrap().push(line)),
            checkpoint: Some(Arc::new(move |checkpoint| {
                saved_sink.lock().unwrap().push(checkpoint)
            })),
            opener: Some(mock.opener()),
            remote_source: None,
            restored_from: None,
            ended: None,
        });
        mock.release.notify_one();
        assert_eq!(subject.start().await.unwrap(), vec!["s1 busy (1 attached)"]);
        {
            let opened = mock.opened.lock().unwrap();
            (opened[0].handlers.record)(json!({"type":"agent_idle","sessionId":"s1"}));
            (opened[0].handlers.record)(
                json!({"type":"session_status","sessionId":"s1","status":"idle","seq":4}),
            );
            (opened[0].handlers.batch_end)();
        }
        assert_eq!(
            *lines.lock().unwrap(),
            vec!["rpc s1 (s1) status busy -> idle seq=4"]
        );
        let latest = checkpoints.lock().unwrap().last().cloned().unwrap();
        assert_eq!(latest.statuses["/tmp/h.sock#s1"], "idle");
        assert_eq!(latest.hosts["/tmp/h.sock"].generation, "1");
        let saved: RpcMonitorCheckpoint = serde_json::from_value(json!({
            "hosts":{"/tmp/h.sock":{"instanceId":"i-0","generation":"0"}},
            "statuses":{"/tmp/h.sock#s1":"busy","/tmp/h.sock#s2":"idle"}}))
        .unwrap();
        assert_eq!(
            subject.diff_since(&saved),
            vec![
                "rpc host /tmp/h.sock restarted (generation 0 -> 1)",
                "rpc s1 status busy -> idle (changed while detached)",
                "rpc s2 closed (gone while detached)",
            ]
        );
        subject.stop();
    }
}
