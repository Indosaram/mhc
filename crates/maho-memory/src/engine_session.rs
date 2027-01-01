//! The engine inside `<builtin:memory>`: per-session binding, the per-turn prompt work, the
//! settle/compaction/shutdown hooks that drive the lanes, and the engine commands.
//!
//! Behaviour spec: `docs/cleanroom/specs/memory-engine.md` §0-§2, §4, §6-§9. The store, prompt,
//! tools, recall and lanes live in their own modules; this one only decides when each runs.
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use maho_ext_api::{
    ChildPermissions, ExtensionContext, ExtensionEvent, Model, ModelRegistry, NotificationType,
};
use serde_json::Value;

use crate::engine::{
    BINDING_ENTRY_TYPE, CommittedFile, EngineConfig, LEGACY_BINDING_ENTRY_TYPE, MemoryStore,
    binding_data, bound_identity, git_available, identity_for, lane_child,
};
use crate::facts_lane::{FactsOutcome, ModelFuture, RunningGuard, TextModel};
use crate::reflection_lane::{ProcessChild, RunReport, RunSelection};
use crate::reflection_machine::DreamOrigin;
use crate::reflection_reservation::ReservationResult;
use crate::reminders::RemindersState;
use crate::write_guard::{self, SessionRole};

/// What the engine adds to one turn.
#[derive(Debug, Default)]
pub struct TurnAdditions {
    pub system_prompt: Option<String>,
    pub recall: Option<String>,
}

struct CachedCommitted {
    head: String,
    files: Arc<Vec<CommittedFile>>,
    recall_corpus: Option<Arc<crate::select::PreparedRecallCorpus>>,
}

struct SessionState {
    store: MemoryStore,
    config: EngineConfig,
    reminders: Mutex<RemindersState>,
    reported_omitted: AtomicBool,
    warned_size: AtomicBool,
    settles: AtomicU64,
    turn_generation: AtomicU64,
    /// Signalled after each `turn_generation` step, so an idle timer it outdates ends at once.
    turn_started: tokio::sync::Notify,
    /// Runs this session launched or reserved, for the completion and health cards.
    tracker: Mutex<crate::cards::CompletionTracker>,
    /// The committed files last read for the projection, with the `HEAD` they were read at and
    /// their lazily built recall corpus.
    committed: Mutex<Option<CachedCommitted>>,
}

const SESSION_CLOSED_BIT: u64 = 1 << 63;

impl SessionState {
    /// Counts a new turn and ends the idle timers waiting on an earlier one.
    fn begin_turn(&self) {
        self.turn_generation.fetch_add(1, Ordering::SeqCst);
        self.turn_started.notify_waiters();
    }

    /// Marks the session closed and wakes any waiting idle-dream timers or completion watchers.
    fn shutdown(&self) {
        self.turn_generation
            .fetch_or(SESSION_CLOSED_BIT, Ordering::SeqCst);
        self.turn_started.notify_waiters();
    }

    fn is_closed(&self) -> bool {
        self.turn_generation.load(Ordering::SeqCst) & SESSION_CLOSED_BIT != 0
    }

    fn tracker(&self) -> std::sync::MutexGuard<'_, crate::cards::CompletionTracker> {
        self.tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Waits `idle`; whether no turn began since the count was `generation` and the session did not
    /// shut down. A turn that begins or a shutdown meanwhile ends the wait immediately.
    async fn stays_idle(&self, generation: u64, idle: Duration) -> bool {
        // Register as a waiter before checking `turn_generation` so a concurrent `begin_turn` or
        // `shutdown` cannot slip in between the check and the first poll.
        let turn_started = self.turn_started.notified();
        tokio::pin!(turn_started);
        turn_started.as_mut().enable();
        !self.is_closed()
            && self.turn_generation.load(Ordering::SeqCst) == generation
            && tokio::time::timeout(idle, turn_started).await.is_err()
    }

    /// The store's committed files and the `HEAD` commit they were read at, read again only when
    /// `HEAD` names another commit than at the last read (a commit's tree never changes).
    fn committed_files_with_head(
        &self,
    ) -> Result<(Option<String>, Arc<Vec<CommittedFile>>), String> {
        let Some(head) = self.store.head() else {
            return Ok((None, Arc::default()));
        };
        let mut committed = self
            .committed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cached) = committed.as_ref()
            && cached.head == head
        {
            return Ok((Some(head), Arc::clone(&cached.files)));
        }
        let files = Arc::new(self.store.committed_files_at(&head)?);
        *committed = Some(CachedCommitted {
            head: head.clone(),
            files: Arc::clone(&files),
            recall_corpus: None,
        });
        Ok((Some(head), files))
    }

    /// The store's committed files, read again only when `HEAD` names another commit than at the
    /// last read (a commit's tree never changes).
    #[cfg(test)]
    fn committed_files(&self) -> Result<Arc<Vec<CommittedFile>>, String> {
        self.committed_files_with_head().map(|(_, files)| files)
    }

    /// The prepared recall corpus for an already-resolved `head` SHA, built at most once per
    /// commit SHA and shared across every prompt turn until `HEAD` moves.
    // PERF-DIVERGENCE(memory-engine.md §6): caches the lazily-built inverted BM25 index,
    // pre-normalized haystacks, and CJK share per `HEAD` commit alongside `committed_files`,
    // reusing the `HEAD` already resolved for the turn's projection without spawning a second
    // `git` process.
    fn recall_corpus_for_head(
        &self,
        head: Option<&str>,
    ) -> Result<Arc<crate::select::PreparedRecallCorpus>, String> {
        let Some(head) = head else {
            return Ok(Arc::new(crate::select::PreparedRecallCorpus::new(
                Vec::new(),
                None,
            )));
        };
        let mut committed = self
            .committed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let files = match committed.as_mut() {
            Some(cached) if cached.head == head => {
                if let Some(corpus) = cached.recall_corpus.as_ref() {
                    return Ok(Arc::clone(corpus));
                }
                Arc::clone(&cached.files)
            }
            _ => {
                let files = Arc::new(self.store.committed_files_at(head)?);
                *committed = Some(CachedCommitted {
                    head: head.to_owned(),
                    files: Arc::clone(&files),
                    recall_corpus: None,
                });
                files
            }
        };
        let corpus = Arc::new(crate::engine_recall::prepare_committed_corpus(
            &files,
            Some(head.to_owned()),
        ));
        if let Some(cached) = committed.as_mut() {
            cached.recall_corpus = Some(Arc::clone(&corpus));
        }
        Ok(corpus)
    }

    /// The prepared recall corpus for `HEAD`, built at most once per commit SHA and shared across
    /// every prompt turn until `HEAD` moves.
    #[cfg(test)]
    fn recall_corpus(&self) -> Result<Arc<crate::select::PreparedRecallCorpus>, String> {
        let head = self.store.head();
        self.recall_corpus_for_head(head.as_deref())
    }
}

/// One process's engine.
pub struct Engine {
    root: PathBuf,
    cwd: PathBuf,
    view: Value,
    off_reason: Option<String>,
    warned_off: AtomicBool,
    /// Whether this engine already ran the adoption check for its working directory (§2.5).
    adoption_checked: AtomicBool,
    sessions: Mutex<HashMap<String, Arc<SessionState>>>,
    role: Arc<SessionRole>,
    save_reminder: crate::save_reminder::SaveReminder,
    advisor: Arc<crate::recall_helper::Advisor>,
    /// The extension API session entries are appended through when a background task finishes.
    sender: Mutex<Option<Arc<maho_ext_api::ExtensionApi>>>,
    /// The session's permission mode and tool exclusions as last read from the sender's runtime.
    lane_permissions: Mutex<ChildPermissions>,
}

fn process_env() -> BTreeMap<String, String> {
    maho_support::utf8_env().into_iter().collect()
}

/// The user and assistant text of the session's history: all that the facts, reflection and dream
/// steps read of it.
// PERF-DIVERGENCE(memory-engine.md §7.1, §8.1): every settle copied the whole history, tool results
// included; this materializes one user or assistant message at a time and keeps only its text.
fn conversation_of(ctx: &ExtensionContext) -> crate::facts_lane::Conversation {
    let history_len = std::cell::Cell::new(0);
    let mut entries = Vec::new();
    ctx.session_manager.for_each_entry_where(
        &|entry| {
            history_len.set(history_len.get() + 1);
            crate::recall_helper::is_activity_message(entry)
        },
        &mut |entry| {
            entries.extend(crate::reflection_lane::conversation_entry(&entry_value(
                entry,
            )));
        },
    );
    crate::facts_lane::Conversation {
        entries,
        history_len: history_len.get(),
    }
}

/// The session's entries as JSON values with their `type` and `id`.
fn entries_of(ctx: &ExtensionContext) -> Vec<Value> {
    ctx.session_manager
        .get_entries()
        .into_iter()
        .map(entry_value)
        .collect()
}

/// One session entry as `entries_of` gives it: its JSON value with its `type` and `id`.
pub fn entry_value(entry: maho_ext_api::SessionEntry) -> Value {
    let mut data = entry.data;
    if let Some(object) = data.as_object_mut() {
        object
            .entry("type")
            .or_insert_with(|| Value::String(entry.kind.clone()));
        object
            .entry("id")
            .or_insert_with(|| Value::String(entry.id.clone()));
    }
    data
}

/// `bound_identity(entries_of(ctx).iter(), root)` for the session `session`, reading only its
/// newest binding entry.
///
/// PERF-DIVERGENCE(senpi-memory session binding): upstream scans every session entry for the newest
/// binding; this walks the history newest first through `for_each_entry_rev_where`, whose `keep`
/// reads only `type` and `customType`, and stops at the first entry `bound_identity` would take.
/// `bound_identity` decides on the newest `custom` binding entry alone, so it gives the same
/// answer on that one entry as on the whole history.
fn session_bound_identity(
    session: &dyn maho_ext_api::SessionManager,
    root: &Path,
) -> Option<String> {
    let mut latest = None;
    session.for_each_entry_rev_where(&is_binding_entry, &mut |entry| {
        let value = entry_value(entry);
        if value.get("type").and_then(Value::as_str) == Some("custom") {
            latest = Some(value);
            std::ops::ControlFlow::Break(())
        } else {
            std::ops::ControlFlow::Continue(())
        }
    });
    bound_identity(latest.iter(), root)
}

/// Whether an entry, in its resident form, may be a binding entry. A missing `type` is accepted
/// because `entry_value` fills it from the entry's kind.
fn is_binding_entry(data: &Value) -> bool {
    matches!(
        data.get("type").and_then(Value::as_str),
        None | Some("custom")
    ) && matches!(
        data.get("customType").and_then(Value::as_str),
        Some(BINDING_ENTRY_TYPE | LEGACY_BINDING_ENTRY_TYPE)
    )
}

/// A test session whose `for_each_entry_where` and `for_each_entry_rev_where` give `keep` each
/// entry's resident form, in which every string of 64 bytes or more is a resident token, so a filter
/// that reads more than the short identifying fields changes the result. `get_entries` is the whole
/// history (every branch); `materialized` counts the entries the two visitors handed out.
#[cfg(test)]
pub(crate) struct ResidentHistory {
    history: Vec<Value>,
    pub(crate) materialized: std::sync::atomic::AtomicUsize,
    /// The file the session is saved in; `None` for a `--no-session` run.
    file: Option<PathBuf>,
}

#[cfg(test)]
impl ResidentHistory {
    pub(crate) fn new(history: Vec<Value>) -> Self {
        Self {
            history,
            materialized: std::sync::atomic::AtomicUsize::new(0),
            file: None,
        }
    }

    fn visited(&self, value: &Value) -> maho_ext_api::SessionEntry {
        self.materialized.fetch_add(1, Ordering::Relaxed);
        Self::entry(value)
    }
    fn resident(value: &Value) -> Value {
        match value {
            Value::String(text) if text.len() >= 64 => Value::String(format!(
                "{}{}",
                maho_ext_api::RESIDENT_STRING_PREFIX,
                text.len()
            )),
            Value::Array(items) => Value::Array(items.iter().map(Self::resident).collect()),
            Value::Object(object) => Value::Object(
                object
                    .iter()
                    .map(|(key, item)| (key.clone(), Self::resident(item)))
                    .collect(),
            ),
            other => other.clone(),
        }
    }

    fn entry(value: &Value) -> maho_ext_api::SessionEntry {
        let text = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
        maho_ext_api::SessionEntry {
            id: text("id").unwrap_or_default(),
            parent_id: text("parentId"),
            timestamp: text("timestamp").unwrap_or_default(),
            kind: text("type").unwrap_or_default(),
            data: value.clone(),
        }
    }
}

#[cfg(test)]
impl maho_ext_api::ToolSessionManager for ResidentHistory {
    fn session_id(&self) -> &str {
        "s1"
    }
    fn session_file(&self) -> Option<&Path> {
        self.file.as_deref()
    }
}

#[cfg(test)]
impl maho_ext_api::SessionManager for ResidentHistory {
    fn get_entries(&self) -> Vec<maho_ext_api::SessionEntry> {
        self.history.iter().map(Self::entry).collect()
    }
    fn for_each_entry_where(
        &self,
        keep: &maho_ext_api::SessionEntryFilter<'_>,
        visit: &mut dyn FnMut(maho_ext_api::SessionEntry),
    ) {
        for value in &self.history {
            if keep(&Self::resident(value)) {
                visit(self.visited(value));
            }
        }
    }
    fn for_each_entry_rev_where(
        &self,
        keep: &maho_ext_api::SessionEntryFilter<'_>,
        visit: &mut maho_ext_api::SessionEntryRevVisit<'_>,
    ) {
        for value in self.history.iter().rev() {
            if keep(&Self::resident(value)) && visit(self.visited(value)).is_break() {
                return;
            }
        }
    }
    fn get_branch(&self) -> Vec<maho_ext_api::SessionEntry> {
        self.get_entries()
    }
    fn get_leaf_id(&self) -> Option<String> {
        None
    }
    fn get_session_name(&self) -> Option<String> {
        None
    }
}

/// The session history of one `agent_settled`: read on first use, then shared by the facts,
/// reflection and idle-dream steps of that settle instead of each reading it again.
struct SettleHistory<T: Clone, R: FnMut() -> T> {
    read: R,
    entries: Option<T>,
}

impl<T: Clone, R: FnMut() -> T> SettleHistory<T, R> {
    fn new(read: R) -> Self {
        Self {
            read,
            entries: None,
        }
    }

    /// A copy of the history, kept for the later steps.
    fn snapshot(&mut self) -> T {
        let Self { read, entries } = self;
        entries.get_or_insert_with(read).clone()
    }

    /// The history itself; the next step reads it again unless it is [`Self::restore`]d.
    fn take(&mut self) -> T {
        self.entries.take().unwrap_or_else(&mut self.read)
    }

    fn restore(&mut self, entries: T) {
        self.entries = Some(entries);
    }
}

/// `reflection_lane::on_settled` on tokio's blocking pool, awaited: its journal rewrite and the
/// scheduler lock (whose contended wait sleeps up to five seconds) stay off the runtime thread.
/// A panic is raised again here; the entries come back for the settle's later steps.
async fn settle_reflection(
    state: Arc<SessionState>,
    session: String,
    conversation: crate::facts_lane::Conversation,
    sessions_dir: Option<PathBuf>,
) -> (
    Result<Option<ReservationResult>, String>,
    crate::facts_lane::Conversation,
) {
    crate::facts_lane::off_runtime(move || {
        let settled = crate::reflection_lane::on_settled(
            &state.store,
            &state.config,
            &session,
            &conversation.entries,
            sessions_dir.as_deref(),
        );
        (settled, conversation)
    })
    .await
}

/// Whether `ctx` still belongs to the active extension runtime. Checking does not panic, unlike
/// the session calls on a retired context; a context without bound actions is always live.
pub(crate) fn context_live(ctx: &ExtensionContext) -> bool {
    ctx.session_manager
        .extension_context_actions()
        .is_none_or(|actions| actions.assert_active().is_ok())
}

fn model_ref(model: &Model) -> String {
    format!("{}/{}", model.provider, model.id)
}

/// A [`TextModel`] backed by the session's model registry.
pub struct RegistryModel {
    pub registry: Arc<dyn ModelRegistry>,
    pub model: Model,
    pub cwd: PathBuf,
}

impl TextModel for RegistryModel {
    fn complete(&self, system: String, user: String) -> ModelFuture {
        let registry = Arc::clone(&self.registry);
        let model = self.model.clone();
        let cwd = self.cwd.to_string_lossy().into_owned();
        Box::pin(async move {
            let auth = registry
                .get_api_key_and_headers(&model)
                .await
                .map_err(|error| error.message)?;
            let context = maho_ai::types::Context {
                system_prompt: Some(system),
                messages: vec![maho_ai::types::Message::User(maho_ai::types::UserMessage {
                    details: None,
                    content: maho_ai::types::UserContent::Text(user),
                    timestamp: jiff::Timestamp::now().as_millisecond(),
                })],
                tools: Some(Vec::new()),
                active_tool_names: None,
            };
            let mut options = maho_ai::types::SimpleStreamOptions::default();
            options.stream.request.api_key = auth.auth.api_key;
            options.stream.request.headers = auth.auth.headers;
            options.stream.request.env = auth.env;
            options.stream.request.cwd = Some(cwd);
            options.stream.extra_body = auth.extra_body;
            let stream = registry
                .stream_simple(&model, &context, Some(options))
                .map_err(|error| error.message)?;
            let mut reply = String::new();
            let outcome = loop {
                match stream.next().await {
                    Err(error) => break Err(error.message),
                    Ok(None) => break Ok(()),
                    Ok(Some(event)) => match event {
                        maho_ai::types::AssistantMessageEvent::TextDelta { delta, .. } => {
                            reply.push_str(&delta);
                        }
                        maho_ai::types::AssistantMessageEvent::Done { .. } => break Ok(()),
                        maho_ai::types::AssistantMessageEvent::Error { error, .. } => {
                            break Err(error
                                .error_message
                                .filter(|message| !message.is_empty())
                                .unwrap_or_else(|| "the model request failed".to_owned()));
                        }
                        _ => {}
                    },
                }
            };
            let _ignored = stream.cancel().await;
            outcome.map(|()| reply)
        })
    }
}

/// Tell the session about agreements a background extraction promoted to `needs-human`, one
/// `omo-memory:agreement-flagged` entry each (`memory-surface.md` §8.1).
fn announce_flagged(store: &MemoryStore, sender: &maho_ext_api::ExtensionApi, flagged: &[String]) {
    if flagged.is_empty() {
        return;
    }
    let book = crate::agreements::Agreements::parse(
        &store
            .committed_text(crate::facts_lane::AGREEMENTS_PATH)
            .unwrap_or_default(),
    );
    for id in flagged {
        let Some(data) = book.flagged_data(id) else {
            continue;
        };
        if let Err(error) = sender.append_entry(crate::cards::AGREEMENT_FLAGGED, Some(data)) {
            crate::engine::warn(&format!("memory agreement notice: {}", error.message));
        }
    }
}

/// A detached `mhc memory run-lane` to start: the reflection lane, plus a facts hand-off.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaneLaunch {
    pub identity: String,
    pub cwd: PathBuf,
    pub facts_session: Option<PathBuf>,
    /// The launching session's permission mode and tool exclusions, which the lane's children keep.
    pub permissions: ChildPermissions,
}

impl LaneLaunch {
    pub fn args(&self) -> Vec<std::ffi::OsString> {
        let mut args: Vec<std::ffi::OsString> = vec![
            "memory".into(),
            "run-lane".into(),
            "--identity".into(),
            self.identity.clone().into(),
            "--cwd".into(),
            self.cwd.clone().into_os_string(),
        ];
        if let Some(path) = &self.facts_session {
            args.push("--facts-session".into());
            args.push(path.clone().into_os_string());
        }
        for arg in self.permissions.args() {
            args.push(arg.into());
        }
        args
    }
}

/// Spawn `mhc memory run-lane` in its own process group with null stdio, so the run outlives this
/// session (§8.2). On Windows it also gets a hidden console of its own: closing a console ends
/// every process attached to it, and without any console each program the run starts would open a
/// window.
fn spawn_detached_child(launch: &LaneLaunch) -> Option<std::process::Child> {
    let Ok(executable) = std::env::current_exe() else {
        crate::engine::warn("memory lane: the current executable is unknown");
        return None;
    };
    let mut command = std::process::Command::new(&executable);
    command
        .args(launch.args())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    #[cfg(windows)]
    {
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::os::windows::process::CommandExt::creation_flags(
            &mut command,
            CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW,
        );
    }
    match command.spawn() {
        Ok(child) => Some(child),
        Err(error) => {
            crate::engine::warn(&format!(
                "memory lane launch: {}: {error}",
                executable.display()
            ));
            None
        }
    }
}

type LaneStoreKey = (String, PathBuf);

/// Per-store active `mhc memory run-lane` tracker. At most one detached `run-lane` child and one
/// reaper thread run per store while the parent process is alive; additional launches for the same
/// store coalesce into a single `pending_relaunch` slot that runs as soon as the active child exits
/// (and `run_lane_command` drains all pending snapshots in `facts-queue/pending/`).
static DETACHED_LANES: OnceLock<Mutex<HashMap<LaneStoreKey, Option<LaneLaunch>>>> = OnceLock::new();

fn detached_lanes() -> &'static Mutex<HashMap<LaneStoreKey, Option<LaneLaunch>>> {
    DETACHED_LANES.get_or_init(Mutex::default)
}

fn launch_detached(launch: &LaneLaunch) {
    let key = (launch.identity.clone(), launch.cwd.clone());
    {
        let mut active = detached_lanes()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pending) = active.get_mut(&key) {
            // A `run-lane` child is already active for this store; coalesce into one follow-up
            // launch so rapid session churn cannot accumulate unbounded children or reaper threads.
            *pending = Some(launch.clone());
            return;
        }
        active.insert(key.clone(), None);
    }
    let Some(first_child) = spawn_detached_child(launch) else {
        detached_lanes()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&key);
        return;
    };
    let reaper_key = key.clone();
    let reaper = std::thread::Builder::new()
        .name("memory-lane-reaper".to_owned())
        .spawn(move || {
            let mut child = first_child;
            loop {
                // An exited child that nobody waits for keeps its pid, and the run would look alive.
                let _status = child.wait();
                let next = {
                    let mut active = detached_lanes()
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    match active.get_mut(&reaper_key).and_then(Option::take) {
                        Some(next) => Some(next),
                        None => {
                            active.remove(&reaper_key);
                            None
                        }
                    }
                };
                let Some(next) = next else {
                    break;
                };
                let Some(next_child) = spawn_detached_child(&next) else {
                    detached_lanes()
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&reaper_key);
                    break;
                };
                child = next_child;
            }
        });
    if reaper.is_err() {
        detached_lanes()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&key);
    }
}

/// Owned, lightweight payload for one closed session's memory hand-off. Holds no `SessionState`,
/// `ExtensionContext`, `ExtensionApi`, or recall cache.
struct ShutdownHandoffJob {
    root: PathBuf,
    identity: String,
    config: EngineConfig,
    cwd: PathBuf,
    session: String,
    entries: Vec<Value>,
    sessions_dir: Option<PathBuf>,
    permissions: ChildPermissions,
}

struct HandoffWorkerState {
    queue: VecDeque<ShutdownHandoffJob>,
    in_flight: bool,
    worker_started: bool,
}

/// Single bounded background worker for session-replacement shutdown hand-offs.
///
/// Guarantees:
/// - Every closed session's hand-off runs in FIFO order.
/// - Never two hand-offs at once for one store (strictly serialized by the single worker).
/// - Process exit (`quit`) drains the worker so every closed session's hand-off is persisted on
///   disk before exit, while `DETACHED_LANES` caps active `run-lane` children to one per store
///   (and the active child drains any newly queued snapshots in `facts-queue/pending/`).
/// - Opening a session never waits on this worker.
struct HandoffWorker {
    state: Mutex<HandoffWorkerState>,
    work_ready: Condvar,
    idle: Condvar,
}

impl HandoffWorker {
    fn new() -> Self {
        Self {
            state: Mutex::new(HandoffWorkerState {
                queue: VecDeque::new(),
                in_flight: false,
                worker_started: false,
            }),
            work_ready: Condvar::new(),
            idle: Condvar::new(),
        }
    }

    fn enqueue(&'static self, job: ShutdownHandoffJob) {
        let start_worker = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.queue.push_back(job);
            if state.worker_started {
                false
            } else {
                state.worker_started = true;
                true
            }
        };
        if start_worker {
            let spawned = std::thread::Builder::new()
                .name("memory-handoff".to_owned())
                .spawn(move || self.run_loop());
            if spawned.is_err() {
                // Fallback if OS thread creation fails: drain inline so no hand-off is lost.
                let fallback = {
                    let mut state = self
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    state.worker_started = false;
                    std::mem::take(&mut state.queue)
                };
                for item in fallback {
                    run_handoff_job(item);
                }
                self.idle.notify_all();
                return;
            }
        }
        self.work_ready.notify_one();
    }

    fn drain(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while !state.queue.is_empty() || state.in_flight {
            state = self
                .idle
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    fn run_loop(&self) {
        loop {
            let job = {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                while state.queue.is_empty() {
                    state = self
                        .work_ready
                        .wait(state)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
                state.in_flight = true;
                state.queue.pop_front()
            };
            if let Some(job) = job
                && std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_handoff_job(job)))
                    .is_err()
            {
                crate::engine::warn("memory hand-off: the background hand-off panicked");
            }
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.in_flight = false;
            if state.queue.is_empty() {
                self.idle.notify_all();
            }
        }
    }
}

static PENDING_HANDOFF: OnceLock<HandoffWorker> = OnceLock::new();

fn handoff_worker() -> &'static HandoffWorker {
    PENDING_HANDOFF.get_or_init(HandoffWorker::new)
}

fn run_handoff_job(job: ShutdownHandoffJob) {
    let store = MemoryStore::new(&job.root, &job.identity);
    if let Some(launch) = shutdown_handoff(
        &store,
        &job.config,
        &job.cwd,
        &job.session,
        &job.entries,
        job.sessions_dir.as_deref(),
        job.permissions,
    ) {
        launch_detached(&launch);
    }
}

fn drain_pending_handoffs() {
    if let Some(worker) = PENDING_HANDOFF.get() {
        worker.drain();
    }
}

/// The shutdown work, without touching a model: write the facts hand-off and reserve a shutdown
/// dream, then return the one detached launch that carries both (§7.1, §8.3).
pub fn shutdown_handoff(
    store: &MemoryStore,
    config: &EngineConfig,
    cwd: &Path,
    session: &str,
    entries: &[Value],
    sessions_dir: Option<&Path>,
    permissions: ChildPermissions,
) -> Option<LaneLaunch> {
    let facts_session =
        match crate::facts_lane::prepare_detached(store, config, session, entries, &permissions) {
            Ok(path) => path,
            Err(error) => {
                crate::engine::warn(&format!("memory facts hand-off: {error}"));
                None
            }
        };
    let dream = config.flag("/reflection/enabled", true)
        && config.flag("/dream/enabled", true)
        && config.flag("/dream/shutdown_launch", true)
        && match crate::reflection_lane::request_dream(
            store,
            config,
            session,
            entries,
            sessions_dir,
            DreamOrigin::Shutdown,
            &RunSelection::default(),
        ) {
            Ok(Some(result)) => result.status == "active",
            Ok(None) => false,
            Err(error) => {
                crate::engine::warn(&format!("memory dream: {error}"));
                false
            }
        };
    (dream || facts_session.is_some()).then(|| LaneLaunch {
        identity: store.identity.clone(),
        cwd: cwd.to_path_buf(),
        facts_session,
        permissions,
    })
}

impl Engine {
    /// The engine for a process whose config view is `view`.
    pub fn new(cwd: &Path, view: &Value) -> Self {
        let env = process_env();
        let off_reason = if lane_child(&env) {
            Some(String::new())
        } else if !git_available() {
            Some("git is not available, so persistent memory is off for this session".to_owned())
        } else {
            None
        };
        let root = crate::identity_layout::resolve_memory_root(&env, cwd);
        Self {
            advisor: Arc::new(crate::recall_helper::Advisor::new(&root, cwd, view)),
            root,
            cwd: cwd.to_path_buf(),
            view: view.clone(),
            off_reason,
            warned_off: AtomicBool::new(false),
            adoption_checked: AtomicBool::new(false),
            sessions: Mutex::default(),
            role: Arc::default(),
            save_reminder: crate::save_reminder::SaveReminder::new(),
            sender: Mutex::default(),
            lane_permissions: Mutex::default(),
        }
    }

    /// The engine of a session with this role (`session-policy.md` §4).
    #[must_use]
    pub fn with_role(mut self, role: Arc<SessionRole>) -> Self {
        self.role = role;
        self
    }

    /// Hand the engine the extension API its background tasks append session entries through.
    pub fn attach_sender(&self, sender: Arc<maho_ext_api::ExtensionApi>) {
        *self
            .sender
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(sender);
    }

    /// The permission mode and tool exclusions a lane launched now carries: the session's
    /// `--permission-preset`, `--permission` and `--exclude-tools`, read live from the sender's
    /// runtime. Once that runtime is retired the last values read are kept rather than none.
    fn lane_permissions(&self) -> ChildPermissions {
        let sender = self.sender();
        let mut last = self
            .lane_permissions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(Ok(current)) = sender.map(|sender| ChildPermissions::read(&sender.runtime)) {
            *last = current;
        }
        last.clone()
    }

    /// The mid-task advisor (`memory-surface.md` §6).
    pub fn advisor(&self) -> Arc<crate::recall_helper::Advisor> {
        Arc::clone(&self.advisor)
    }

    /// The store and config of a session that is already bound.
    pub fn bound_store(&self, session: &str) -> Option<(MemoryStore, EngineConfig)> {
        self.cached(session)
            .map(|state| (state.store.clone(), state.config.clone()))
    }

    /// An input arrived; a person's input counts toward the save reminder (§7).
    pub fn on_input(&self, ctx: &ExtensionContext, input_id: &str, from_person: bool) {
        if !self.is_on() || !from_person {
            return;
        }
        let session = ctx.session_manager.session_id();
        self.save_reminder
            .on_input(session, &self.resumed_turns(ctx), input_id, from_person);
    }

    /// The entry a resumed session's user-turn count is restored from; none once it was read.
    fn resumed_turns(&self, ctx: &ExtensionContext) -> Vec<Value> {
        let session = ctx.session_manager.session_id();
        if self.save_reminder.restored(session) {
            return Vec::new();
        }
        crate::save_reminder::persisted_count(ctx.session_manager.as_ref(), session)
    }

    /// The disposition of an input: an accepted person input is persisted as an
    /// `omo-memory:accepted-turns` entry (§7).
    pub fn on_disposition(
        &self,
        ctx: &ExtensionContext,
        sender: &maho_ext_api::ExtensionApi,
        input_id: &str,
        accepted: bool,
    ) {
        let session = ctx.session_manager.session_id();
        if let Some(data) = self
            .save_reminder
            .on_disposition(session, input_id, accepted)
            && let Err(error) =
                sender.append_entry(crate::save_reminder::ACCEPTED_TURNS_ENTRY, Some(data))
        {
            crate::engine::warn(&format!("memory turn count: {}", error.message));
        }
    }

    /// The trailers a `memory_apply_patch` commit in `session` carries, and the turn it records.
    pub fn save_trailers(&self, session: &str) -> (u64, Vec<String>) {
        let turn = self.save_reminder.turns(session);
        if session.is_empty() {
            return (turn, Vec::new());
        }
        (
            turn,
            vec![
                format!("{}: {session}", crate::save_reminder::SESSION_TRAILER),
                format!("{}: {turn}", crate::save_reminder::TURN_TRAILER),
            ],
        )
    }

    /// A `memory_apply_patch` commit landed: the save reminder's count restarts.
    pub fn saved(&self, session: &str, turn: u64) {
        self.save_reminder.on_saved(session, turn);
    }

    /// Run the adoption of path-keyed stores (§2.5) for this engine's working directory once:
    /// its first writable open of the directory's own store.
    fn adopt_once(&self, store: &MemoryStore) {
        if self.role.memory_denied() || self.adoption_checked.swap(true, Ordering::SeqCst) {
            return;
        }
        crate::adoption::adopt_for_cwd(&self.root, &self.view, &self.cwd, store);
        if let Err(error) =
            crate::sync_port::record_bank(store, crate::banks::Scoping::from_env(), &self.cwd)
        {
            crate::engine::warn(&format!("memory sync: recording the recall bank: {error}"));
        }
    }

    pub fn is_on(&self) -> bool {
        self.off_reason.is_none()
    }

    /// The memory root every identity lives under.
    pub fn memory_root(&self) -> &Path {
        &self.root
    }

    /// Whether this session may not change memory: it is recall-only (`memory_write=deny`, or a
    /// recorded binding says so). Every command that writes asks this through its host.
    pub fn memory_denied(&self) -> bool {
        self.role.memory_denied()
    }

    /// Whether the facts and reflection lanes may take this session's transcript: never in a
    /// recall-only session (§4.6).
    pub fn lanes_allowed(&self) -> bool {
        !self.memory_denied()
    }

    /// Whether `session` belongs to a `--no-session` run: it has no file, or such a run started it
    /// (its own file is only kept for resuming it).
    fn unsaved(&self, session: &dyn maho_ext_api::SessionManager) -> bool {
        session.session_file().is_none() || self.lane_permissions().no_memory_lanes
    }

    /// Whether a lane may run for `session`: its transcript is open to the lanes and is saved. A
    /// `--no-session` run leaves nothing behind, so no lane reads it or outlives it.
    fn lanes_run_for(&self, session: &dyn maho_ext_api::SessionManager) -> bool {
        self.lanes_allowed() && !self.unsaved(session)
    }

    fn warn_off_once(&self, ctx: &ExtensionContext) {
        if let Some(reason) = self
            .off_reason
            .as_deref()
            .filter(|reason| !reason.is_empty())
            && !self.warned_off.swap(true, Ordering::Relaxed)
        {
            ctx.ui
                .notify(&format!("Memory: {reason}."), NotificationType::Warning);
        }
    }

    fn cached(&self, session: &str) -> Option<Arc<SessionState>> {
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session)
            .cloned()
    }

    /// The session's store; binds (and records the binding) on the first real turn (§2.4).
    fn session(
        &self,
        ctx: &ExtensionContext,
        append: Option<&maho_ext_api::ExtensionApi>,
    ) -> Result<Arc<SessionState>, String> {
        let session = ctx.session_manager.session_id().to_owned();
        if let Some(state) = self.cached(&session) {
            return Ok(state);
        }
        self.bind(
            &session,
            session_bound_identity(ctx.session_manager.as_ref(), &self.root),
            append,
            false,
        )
    }

    /// Open the store of `bound` (else this directory's identity) for `session`. With a sender the
    /// session is cached and a binding entry is appended when it had none or when `record` asks for
    /// one; a recall-only session's binding carries the denial marker (§4.2).
    fn bind(
        &self,
        session: &str,
        bound: Option<String>,
        append: Option<&maho_ext_api::ExtensionApi>,
        record: bool,
    ) -> Result<Arc<SessionState>, String> {
        let identity = bound
            .clone()
            .unwrap_or_else(|| identity_for(&self.view, &self.cwd));
        let store = MemoryStore::new(&self.root, &identity);
        store.open()?;
        if bound.is_none() {
            self.adopt_once(&store);
        }
        let state = Arc::new(SessionState {
            config: EngineConfig::for_identity(&self.view, &identity),
            store,
            reminders: Mutex::default(),
            reported_omitted: AtomicBool::new(false),
            warned_size: AtomicBool::new(false),
            settles: AtomicU64::new(0),
            turn_generation: AtomicU64::new(0),
            turn_started: tokio::sync::Notify::new(),
            tracker: Mutex::default(),
            committed: Mutex::default(),
        });
        let Some(sender) = append else {
            return Ok(state);
        };
        if record || bound.is_none() {
            sender
                .append_entry(
                    BINDING_ENTRY_TYPE,
                    Some(self.binding_entry_data(&state.store)),
                )
                .map_err(|error| error.message)?;
        }
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(session.to_owned(), Arc::clone(&state));
        if !self.role.memory_denied() {
            let store = state.store.clone();
            std::thread::spawn(move || store.collect_garbage());
        }
        Ok(state)
    }

    /// The data of a new binding entry: a recall-only session's carries the denial marker.
    fn binding_entry_data(&self, store: &MemoryStore) -> Value {
        let mut data = binding_data(store, jiff::Timestamp::now().as_millisecond());
        if self.role.memory_denied() {
            write_guard::mark_binding(&mut data);
        }
        data
    }

    /// `session_start`: a binding recorded as recall-only makes the session recall-only, and a
    /// restricted session binds now, recording a fresh binding entry for this open instead of
    /// waiting for the first turn (§4.2); then the away summary, and the footer status of a session
    /// that is already bound (`memory-surface.md` §1, §11). Returns the identity the session is
    /// bound to, if any.
    pub fn on_session_start(
        &self,
        ctx: &ExtensionContext,
        sender: &maho_ext_api::ExtensionApi,
    ) -> Result<Option<String>, String> {
        let mut entries = Vec::new();
        ctx.session_manager
            .for_each_entry_where(&is_binding_entry, &mut |entry| {
                entries.push(entry_value(entry));
            });
        if write_guard::binding_denies(&entries) {
            self.role.deny_memory_writes();
        }
        let mut bound = bound_identity(entries.iter(), &self.root);
        if !self.is_on() {
            return Ok(bound);
        }
        if self.role.restricted() {
            let session = ctx.session_manager.session_id().to_owned();
            let state = self.bind(&session, bound.clone(), Some(sender), true)?;
            bound = Some(state.store.identity.clone());
        }
        if ctx.session_manager.is_child_session() {
            return Ok(bound);
        }
        let identity = bound
            .clone()
            .unwrap_or_else(|| identity_for(&self.view, &self.cwd));
        let store = MemoryStore::new(&self.root, &identity);
        if !store.paths.repo.join(".git").exists() {
            return Ok(bound);
        }
        if let Some(summary) = crate::cards::away_summary(&store, &crate::engine::now_iso()) {
            append_card(sender, crate::cards::REFLECTION_SUMMARY, summary);
        }
        if bound.is_some() {
            publish_status(ctx, &store);
        }
        Ok(bound)
    }

    /// The store an owner request in `session` acts on, binding the session the way its first turn
    /// would when it is not bound yet (`session-policy.md` §9).
    pub fn owner_store(
        &self,
        session: &str,
        bound: Option<String>,
        sender: &maho_ext_api::ExtensionApi,
    ) -> Result<MemoryStore, String> {
        if let Some(reason) = &self.off_reason {
            return Err(if reason.is_empty() {
                "the memory engine is off inside a memory lane".to_owned()
            } else {
                reason.clone()
            });
        }
        if let Some(state) = self.cached(session) {
            return Ok(state.store.clone());
        }
        Ok(self
            .bind(session, bound, Some(sender), false)?
            .store
            .clone())
    }

    /// Projection, reminder and note recall for one `before_agent_start` (§4, §6).
    pub fn before_agent_start(
        &self,
        ctx: &ExtensionContext,
        sender: &maho_ext_api::ExtensionApi,
        prompt: &str,
        trigger: &str,
        preview: bool,
        system_prompt: &str,
    ) -> TurnAdditions {
        self.warn_off_once(ctx);
        if !self.is_on() {
            return TurnAdditions::default();
        }
        // PERF-DIVERGENCE(memory engine §4, §6): the hook copies the whole session history up
        // front; here each step (binding, save reminder, recall) reads only the entries it uses.
        let state = match self.session(ctx, (!preview).then_some(sender)) {
            Ok(state) => state,
            Err(error) => {
                ctx.ui
                    .notify(&format!("Memory: {error}"), NotificationType::Warning);
                return TurnAdditions::default();
            }
        };
        let store = &state.store;
        let mut additions = TurnAdditions::default();
        if !preview {
            state.begin_turn();
            if let Some(model) = &ctx.model {
                let available: Vec<String> = ctx
                    .model_registry
                    .get_available()
                    .iter()
                    .map(model_ref)
                    .collect();
                crate::reflection_lane::remember_session_model(
                    store,
                    Some(&model_ref(model)),
                    &available,
                );
            }
        }
        // PERF-DIVERGENCE(memory engine §4.4, memory-surface §1): the reminder and the footer each
        // run `git status`; this port reads it once per turn and gives the footer its dirty flag.
        let snapshot = if preview {
            None
        } else {
            crate::engine_prompt::repo_snapshot(store).ok()
        };
        let reminder = if preview {
            None
        } else {
            let repo_reminder = snapshot.as_ref().and_then(|snapshot| {
                let mut reminders = state
                    .reminders
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                crate::engine_prompt::reminder_for(snapshot, &mut reminders)
            });
            // The save reminder ranks below the repository reminders: it waits until none of
            // those is due, and keeps its place in the meantime.
            repo_reminder.or_else(|| {
                (trigger == "prompt")
                    .then(|| {
                        self.save_reminder.due_line(
                            ctx.session_manager.session_id(),
                            &self.resumed_turns(ctx),
                            store,
                            &state.config,
                        )
                    })
                    .flatten()
            })
        };
        let now = jiff::Timestamp::now().as_millisecond();
        // PERF-DIVERGENCE(memory engine §4.1, §6): every turn reads the committed files twice
        // (projection, then recall) with `ls-tree` and `cat-file --batch`; this port reads them once
        // per `HEAD` commit and shares them between the two.
        let files_with_head = state.committed_files_with_head();
        let projected = files_with_head
            .as_ref()
            .map_err(String::clone)
            .map(|(_, files)| {
                crate::engine_prompt::project_files(
                    store,
                    files,
                    &state.config,
                    now,
                    reminder.as_deref(),
                )
            });
        match projected {
            Ok(projected) => {
                if !projected.omitted.is_empty()
                    && !preview
                    && !state.reported_omitted.swap(true, Ordering::Relaxed)
                {
                    ctx.ui.notify(
                        &format!(
                            "Memory: left out of the prompt: {}",
                            projected.omitted.join(", ")
                        ),
                        NotificationType::Info,
                    );
                }
                if let Some((tokens, limit)) =
                    crate::engine_prompt::over_token_budget(&projected.block, &state.config)
                    && !preview
                    && !state.warned_size.swap(true, Ordering::Relaxed)
                {
                    ctx.ui.notify(
                        &format!(
                            "Memory: the memory block is about {tokens} tokens, over memory.compile_warn_tokens ({limit}). /memfs tokens shows what each file costs."
                        ),
                        NotificationType::Warning,
                    );
                }
                let placed = crate::engine_prompt::place(system_prompt, &projected.block);
                if !preview
                    && let Err(error) = crate::owner_requests::mark_applied(
                        store,
                        ctx.session_manager.session_id(),
                        &placed,
                    )
                {
                    crate::engine::warn(&format!("memory owner receipts: {error}"));
                }
                additions.system_prompt = Some(placed);
            }
            Err(error) => ctx.ui.notify(
                &format!("Memory projection: {error}"),
                NotificationType::Warning,
            ),
        }
        if !preview && trigger == "prompt" && state.config.flag("/recall/enabled", true) {
            let input = crate::engine_recall::recall_input(ctx.session_manager.as_ref(), prompt);
            let max_items = usize::try_from(
                state
                    .config
                    .number("/recall/max_items", crate::engine_recall::DEFAULT_MAX_ITEMS),
            )
            .unwrap_or(2);
            let recall = match files_with_head {
                Ok((head, _)) => state
                    .recall_corpus_for_head(head.as_deref())
                    .and_then(|corpus| {
                        crate::engine_recall::recall_notes_with_corpus(
                            store,
                            ctx.session_manager.session_id(),
                            &input,
                            &corpus,
                            max_items,
                        )
                    }),
                Err(error) => Err(error),
            };
            match recall {
                Ok(recall) => additions.recall = recall,
                Err(error) => crate::engine::warn(&format!("memory recall: {error}")),
            }
        }
        if !preview {
            notice_runs(ctx, sender, &state);
            let dirty = snapshot.map(|snapshot| !snapshot.dirty_paths.is_empty());
            publish_status_with(ctx, &state.store, dirty);
        }
        additions
    }

    fn facts_model(&self, ctx: &ExtensionContext, config: &EngineConfig) -> Option<RegistryModel> {
        let model = match config.text("/facts/model") {
            Some(reference) => {
                let (provider, id) = reference.split_once('/')?;
                ctx.model_registry.find(provider, id)?
            }
            None => ctx.model.clone()?,
        };
        Some(RegistryModel {
            registry: Arc::clone(&ctx.model_registry),
            model,
            cwd: self.cwd.clone(),
        })
    }

    fn start_facts(
        &self,
        ctx: &ExtensionContext,
        state: &Arc<SessionState>,
        trigger: &'static str,
        conversation: impl FnOnce() -> crate::facts_lane::Conversation,
    ) -> Option<tokio::task::JoinHandle<FactsOutcome>> {
        // An extraction writes facts and agreements, so a recall-only session never starts one
        // (`memory-surface.md` §0.4, `session-policy.md` §4.6), nor does a `--no-session` run.
        if !self.lanes_run_for(ctx.session_manager.as_ref())
            || !state.config.flag("/facts/enabled", true)
            || ctx.session_manager.is_child_session()
        {
            return None;
        }
        let model = self.facts_model(ctx, &state.config)?;
        let guard = RunningGuard::try_start(&state.store.identity)?;
        let conversation = conversation();
        let session = ctx.session_manager.session_id().to_owned();
        let state = Arc::clone(state);
        let sender = self.sender();
        Some(tokio::spawn(async move {
            let _guard = guard;
            let outcome = crate::facts_lane::extract(
                &state.store,
                &state.config,
                &session,
                conversation,
                &model,
                trigger,
                Duration::ZERO,
            )
            .await;
            if let FactsOutcome::Failed(error) = &outcome {
                crate::engine::warn(&format!("memory facts: {error}"));
            }
            if let (FactsOutcome::Committed { flagged, .. }, Some(sender)) = (&outcome, &sender) {
                announce_flagged(&state.store, sender, flagged);
            }
            outcome
        }))
    }

    /// `generation` is the turn count when the settle began; `entries` the settle's conversation.
    fn idle_dream(
        &self,
        ctx: &ExtensionContext,
        state: &Arc<SessionState>,
        generation: u64,
        entries: impl FnOnce() -> Vec<Value>,
    ) {
        let minutes = state.config.number("/dream/idle_minutes", 30);
        if minutes == 0
            || !state.config.flag("/reflection/enabled", true)
            || !state.config.flag("/dream/enabled", true)
        {
            return;
        }
        let state = Arc::clone(state);
        let session = ctx.session_manager.session_id().to_owned();
        let sessions_dir = ctx.session_manager.get_session_dir();
        // PERF-DIVERGENCE(memory-engine.md §8.1): the timer ends when a turn outdates it instead of
        // sleeping out the idle time with the conversation in hand.
        let entries = entries();
        let cwd = self.cwd.clone();
        let permissions = self.lane_permissions();
        let sender = self.sender();
        let ctx = ctx.clone();
        tokio::spawn(async move {
            if !state
                .stays_idle(generation, Duration::from_secs(minutes * 60))
                .await
            {
                return;
            }
            let reserved = crate::reflection_lane::request_dream(
                &state.store,
                &state.config,
                &session,
                &entries,
                sessions_dir.as_deref(),
                DreamOrigin::Idle,
                &RunSelection::default(),
            );
            match reserved {
                Ok(Some(result)) => {
                    state.tracker().launched(&result.run.run_id);
                    watch_runs(&ctx, sender.clone(), &state);
                    if result.status == "active" {
                        if let Some(sender) = &sender {
                            let (kind, data) = launch_card(&state, &session, &result);
                            append_card(sender, kind, data);
                        }
                        launch_detached(&LaneLaunch {
                            identity: state.store.identity.clone(),
                            cwd: cwd.clone(),
                            facts_session: None,
                            permissions,
                        });
                    }
                }
                Ok(None) => {}
                Err(error) => crate::engine::warn(&format!("memory dream: {error}")),
            }
        });
    }

    /// `agent_settled`: the facts debounce, the reflection step, and the idle-dream timer (§7.1, §8.1);
    /// then the run cards and the footer status (`memory-surface.md` §1, §11). A recall-only session
    /// runs none of it (`session-policy.md` §4.6); a `--no-session` run only the cards and the status.
    ///
    /// The three steps share one read of the session history, and the reflection step's journal
    /// and scheduler-lock work runs on tokio's blocking pool while the settle awaits it.
    pub async fn on_settled(&self, ctx: &ExtensionContext, sender: &maho_ext_api::ExtensionApi) {
        if !self.lanes_allowed() {
            return;
        }
        let Some(state) = self.cached(ctx.session_manager.session_id()) else {
            return;
        };
        if !self.lanes_run_for(ctx.session_manager.as_ref()) {
            notice_runs(ctx, sender, &state);
            publish_status(ctx, &state.store);
            return;
        }
        // Taken before the reflection await, so a turn started while it runs still cancels the
        // idle dream this settle schedules.
        let generation = state.turn_generation.load(Ordering::Relaxed);
        let session = ctx.session_manager.session_id().to_owned();
        // A session replacement or reload during the reflection await retires `ctx`, after which
        // its session calls panic; until then it is live.
        let mut live = true;
        let mut history = SettleHistory::new(|| conversation_of(ctx));
        let debounce = state
            .config
            .number(
                "/facts/debounce_settles",
                crate::facts_lane::DEFAULT_DEBOUNCE,
            )
            .max(1);
        if state.settles.fetch_add(1, Ordering::Relaxed) + 1 >= debounce {
            state.settles.store(0, Ordering::Relaxed);
            let _detached = self.start_facts(ctx, &state, "settle", || history.snapshot());
        }
        if state.config.flag("/reflection/enabled", true) {
            let (settled, entries) = settle_reflection(
                Arc::clone(&state),
                session.clone(),
                history.take(),
                ctx.session_manager.get_session_dir(),
            )
            .await;
            live = context_live(ctx);
            // An active run's launch card is appended to the session below; the idle dream then
            // reads the history again so it sees that card, as before.
            if !matches!(&settled, Ok(Some(result)) if result.status == "active") {
                history.restore(entries);
            }
            match settled {
                Ok(Some(result)) => {
                    // The reservation is on disk either way, so its runner starts even when the
                    // session is gone; only the launch card needs the live session.
                    self.note_launch(live.then_some(sender), &session, &state, &result);
                    if result.status == "active" {
                        launch_detached(&LaneLaunch {
                            identity: state.store.identity.clone(),
                            cwd: self.cwd.clone(),
                            facts_session: None,
                            permissions: self.lane_permissions(),
                        });
                    }
                }
                Ok(None) => {}
                Err(error) => crate::engine::warn(&format!("memory reflection: {error}")),
            }
        }
        // A run left active by a full machine or by a runner that died has none; start one again.
        if crate::reflection_lane::needs_runner(&state.store, &state.config) {
            launch_detached(&LaneLaunch {
                identity: state.store.identity.clone(),
                cwd: self.cwd.clone(),
                facts_session: None,
                permissions: self.lane_permissions(),
            });
        }
        // The idle dream, run cards and footer belong to a session that was replaced meanwhile.
        if !live {
            return;
        }
        self.idle_dream(ctx, &state, generation, || history.take().entries);
        notice_runs(ctx, sender, &state);
        watch_runs(ctx, self.sender(), &state);
        publish_status(ctx, &state.store);
    }

    /// An accepted compaction marks the conversation for reflection (§8.1).
    pub fn on_compact(&self, ctx: &ExtensionContext, event: &ExtensionEvent) {
        let ExtensionEvent::SessionCompact(maho_ext_api::SessionCompactEvent::Accepted { .. }) =
            event
        else {
            return;
        };
        if !self.lanes_run_for(ctx.session_manager.as_ref()) {
            return;
        }
        if let Some(state) = self.cached(ctx.session_manager.session_id()) {
            crate::reflection_lane::note_compaction(&state.store, ctx.session_manager.session_id());
        }
    }

    /// `session_shutdown`: one last extraction and, when configured, a detached dream (§7.1, §8.3).
    ///
    /// The hand-off serializes the whole transcript and may reserve a dream over other
    /// conversations, so on a session replacement (`/new`, `/resume`, fork) it runs on the single
    /// bounded background hand-off worker over owned data, off the replacement's path. Quit drains
    /// the worker before returning, because the process exits next; a launch still coalesced then
    /// has its snapshot on disk, where the active lane finds it.
    pub fn on_shutdown(&self, ctx: &ExtensionContext, quit: bool) {
        let session = ctx.session_manager.session_id().to_owned();
        crate::footer_status::forget(&session);
        let state = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&session);
        if let Some(state) = &state {
            state.shutdown();
        }
        if !self.lanes_run_for(ctx.session_manager.as_ref())
            || ctx.session_manager.is_child_session()
        {
            if quit {
                drain_pending_handoffs();
            }
            return;
        }
        let Some(state) = state else {
            if quit {
                drain_pending_handoffs();
            }
            return;
        };
        let job = ShutdownHandoffJob {
            root: self.root.clone(),
            identity: state.store.identity.clone(),
            config: state.config.clone(),
            cwd: self.cwd.clone(),
            session,
            entries: entries_of(ctx),
            sessions_dir: ctx.session_manager.get_session_dir(),
            permissions: self.lane_permissions(),
        };
        drop(state);
        // PERF-DIVERGENCE(memory-engine.md §7.1): the spec runs the hand-off inside the
        // shutdown handler; a replacement queues it onto the single bounded worker over owned data.
        handoff_worker().enqueue(job);
        if quit {
            drain_pending_handoffs();
        }
    }

    /// `/reflect [--recent N | --conversation <ids>] [focus]` and `/dream [--auto | --recent N |
    /// --conversation <ids> | --from transcript:<path>] [--to <doc>] [focus]` (§9;
    /// `memory-surface.md` §4). `Err` carries a usage error or the reason the run was not reserved.
    pub fn request(
        &self,
        ctx: &ExtensionContext,
        sender: &maho_ext_api::ExtensionApi,
        dream: bool,
        raw: &str,
    ) -> Result<String, String> {
        match self.off_message() {
            None => self.request_on(ctx, sender, dream, raw),
            Some(message) => Err(message),
        }
    }

    /// Why the engine is off, as one notice line; `None` when it is on.
    pub fn off_message(&self) -> Option<String> {
        match self.off_reason.as_deref()? {
            "" => Some("Memory: the engine is off inside a memory lane.".to_owned()),
            reason => Some(format!("Memory: {reason}.")),
        }
    }

    /// The config view the engine was created with.
    pub fn view(&self) -> &Value {
        &self.view
    }

    /// The identity this session uses: its binding, else this directory's identity.
    pub fn session_identity(&self, ctx: &ExtensionContext) -> String {
        self.identity_of(ctx.session_manager.as_ref())
    }

    /// `session_identity` of the session `session`.
    fn identity_of(&self, session: &dyn maho_ext_api::SessionManager) -> String {
        if let Some(state) = self.cached(session.session_id()) {
            return state.store.identity.clone();
        }
        session_bound_identity(session, &self.root)
            .unwrap_or_else(|| identity_for(&self.view, &self.cwd))
    }

    /// The store a slash command works on (memory-surface §0.2). With `open`, the session is bound
    /// and the store opened (created and seeded when new); without it, nothing is created.
    pub fn command_scope(
        &self,
        ctx: &ExtensionContext,
        sender: &maho_ext_api::ExtensionApi,
        open: bool,
    ) -> Result<crate::commands::CommandScope, String> {
        if let Some(message) = self.off_message() {
            return Err(message);
        }
        let session = ctx.session_manager.session_id().to_owned();
        let (store, config) = if open {
            let state = self.session(ctx, Some(sender))?;
            (state.store.clone(), state.config.clone())
        } else {
            let identity = self.session_identity(ctx);
            (
                MemoryStore::new(&self.root, &identity),
                EngineConfig::for_identity(&self.view, &identity),
            )
        };
        Ok(crate::commands::CommandScope {
            store,
            config,
            session,
            memory_root: self.root.clone(),
        })
    }

    /// `/recompile`: the next turn reports omitted files, the size warning and reminders again.
    pub fn reset_projection_notices(&self, session: &str) {
        if let Some(state) = self.cached(session) {
            state.reported_omitted.store(false, Ordering::Relaxed);
            state.warned_size.store(false, Ordering::Relaxed);
            *state
                .reminders
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = RemindersState::default();
        }
    }

    /// Start one facts extraction for the current session now; whether one started.
    pub fn start_facts_now(&self, ctx: &ExtensionContext) -> bool {
        self.cached(ctx.session_manager.session_id())
            .and_then(|state| self.start_facts(ctx, &state, "retry", || conversation_of(ctx)))
            .is_some()
    }

    /// The model memory commands answer with: `memory.facts.model`, else the session model.
    pub fn text_model(
        &self,
        ctx: &ExtensionContext,
        config: &EngineConfig,
    ) -> Option<RegistryModel> {
        self.facts_model(ctx, config)
    }

    /// Whether this engine has bound `session` to a store.
    pub fn binds(&self, session: &str) -> bool {
        self.cached(session).is_some()
    }

    /// The one-line memory summary of the built-in `/doctor` run by `session` in `cwd`: the
    /// store the session is bound to, else the identity of `cwd` (not necessarily this engine's
    /// directory).
    pub fn doctor_summary(&self, cwd: &Path, session: &str) -> String {
        if let Some(reason) = &self.off_reason {
            return if reason.is_empty() {
                "memory: off inside a memory lane".to_owned()
            } else {
                format!("memory: off ({reason})")
            };
        }
        crate::engine::blocking_in_place(|| {
            let (store, config) = self.doctor_target(cwd, session);
            crate::memory_doctor::run_checks(
                &store,
                &config,
                jiff::Timestamp::now().as_millisecond(),
            )
            .summary_line()
        })
    }

    /// The store `/doctor` summarises: the session's bound one, else the identity of `cwd`.
    fn doctor_target(&self, cwd: &Path, session: &str) -> (MemoryStore, EngineConfig) {
        if let Some(bound) = self.bound_store(session) {
            return bound;
        }
        let view = if cwd == self.cwd {
            self.view.clone()
        } else {
            crate::engine::load_engine_view(cwd, &maho_config::process_env())
        };
        self.doctor_store(cwd, &view)
    }

    /// The store and config `/doctor` summarises for `cwd` under `view`.
    fn doctor_store(&self, cwd: &Path, view: &Value) -> (MemoryStore, EngineConfig) {
        let root = if cwd == self.cwd {
            self.root.clone()
        } else {
            crate::identity_layout::resolve_memory_root(&process_env(), cwd)
        };
        let identity = identity_for(view, cwd);
        (
            MemoryStore::new(&root, &identity),
            EngineConfig::for_identity(view, &identity),
        )
    }

    fn request_on(
        &self,
        ctx: &ExtensionContext,
        sender: &maho_ext_api::ExtensionApi,
        dream: bool,
        raw: &str,
    ) -> Result<String, String> {
        let mut selection = crate::run_scope::parse(raw, dream)?;
        if self.unsaved(ctx.session_manager.as_ref()) {
            return Err("Memory: a session that is not saved starts no memory run.".to_owned());
        }
        let entries = conversation_of(ctx).entries;
        let state = self
            .session(ctx, Some(sender))
            .map_err(|error| format!("Memory: {error}"))?;
        if !state.config.flag("/reflection/enabled", true) {
            return Err("Memory: reflection is turned off (memory.reflection.enabled).".to_owned());
        }
        if dream && !state.config.flag("/dream/enabled", true) {
            return Err("Memory: dreaming is turned off (memory.dream.enabled).".to_owned());
        }
        if let Some(doc) = &selection.target_doc {
            crate::engine_tools::confined(&state.store.paths.repo, doc)
                .map_err(|error| format!("Memory: --to {error}"))?;
        }
        if let Some(path) = selection.transcript.take() {
            selection.transcript = Some(self.cwd.join(path));
        }
        let session = ctx.session_manager.session_id();
        let sessions_dir = ctx.session_manager.get_session_dir();
        let reserved = if dream {
            crate::reflection_lane::request_dream(
                &state.store,
                &state.config,
                session,
                &entries,
                sessions_dir.as_deref(),
                DreamOrigin::Manual,
                &selection,
            )
            .and_then(|result| result.ok_or_else(|| "a dream ran too recently".to_owned()))
        } else {
            crate::reflection_lane::request_reflection(
                &state.store,
                &state.config,
                session,
                &entries,
                sessions_dir.as_deref(),
                &selection,
            )
        };
        let kind = if dream { "Dream" } else { "Reflection" };
        let result = reserved.map_err(|error| format!("Memory: {error}"))?;
        self.note_launch(Some(sender), session, &state, &result);
        watch_runs(ctx, self.sender(), &state);
        let described = crate::run_scope::describe(&selection);
        let scope_text = if described.is_empty() {
            String::new()
        } else {
            format!(" ({})", described.join(", "))
        };
        let active = result.status == "active";
        let revived = !active && crate::reflection_lane::needs_runner(&state.store, &state.config);
        if active || revived {
            launch_detached(&LaneLaunch {
                identity: state.store.identity.clone(),
                cwd: self.cwd.clone(),
                facts_session: None,
                permissions: self.lane_permissions(),
            });
        }
        if active {
            Ok(format!(
                "{kind} run {} started{scope_text}.",
                result.run.run_id
            ))
        } else if revived {
            Ok(format!(
                "{kind} run {} queued{scope_text}; the run ahead of it had stopped and was restarted.",
                result.run.run_id
            ))
        } else {
            Ok(format!(
                "{kind} run {} queued behind the run in progress{scope_text}.",
                result.run.run_id
            ))
        }
    }

    /// Track a reserved run for its completion card; an active run also gets its launch card in
    /// `session`, unless `sender` is `None` because that session was replaced.
    fn note_launch(
        &self,
        sender: Option<&maho_ext_api::ExtensionApi>,
        session: &str,
        state: &Arc<SessionState>,
        result: &ReservationResult,
    ) {
        state.tracker().launched(&result.run.run_id);
        if let Some(sender) = sender
            && result.status == "active"
        {
            let (kind, data) = launch_card(state, session, result);
            append_card(sender, kind, data);
        }
    }

    fn sender(&self) -> Option<Arc<maho_ext_api::ExtensionApi>> {
        self.sender
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// After a successful `memory_apply_patch`: refresh the footer, and append the persona card
    /// when the commit touched a soul file and `memory.soul.edit_notice` is on.
    pub fn after_patch(
        &self,
        ctx: &ExtensionContext,
        sender: &maho_ext_api::ExtensionApi,
        details: &Value,
    ) {
        let Some((store, config)) = self.store_for(ctx.session_manager.session_id()) else {
            return;
        };
        publish_status(ctx, &store);
        if let Some(data) = soul_card_data(&store, &config, details) {
            append_card(sender, crate::cards::SOUL_UPDATED, data);
        }
    }

    /// `<repo>/skills` of the session's identity, when the engine is on and the directory exists
    /// (`memory-surface.md` §10).
    pub fn skills_dir(&self, ctx: &ExtensionContext) -> Option<PathBuf> {
        if !self.is_on() {
            return None;
        }
        skills_dir_of(&self.root, &self.session_identity(ctx))
    }

    /// The store a tool call in `session` writes to: its binding, else this directory's identity.
    pub fn store_for(&self, session: &str) -> Option<(MemoryStore, EngineConfig)> {
        if !self.is_on() {
            return None;
        }
        if let Some(state) = self.cached(session) {
            return Some((state.store.clone(), state.config.clone()));
        }
        let identity = identity_for(&self.view, &self.cwd);
        let store = MemoryStore::new(&self.root, &identity);
        store.open().ok()?;
        self.adopt_once(&store);
        Some((store, EngineConfig::for_identity(&self.view, &identity)))
    }

    /// The engine's one-line status for this directory.
    pub fn status_line(&self) -> String {
        crate::engine::status_line(&self.root, &self.view, &self.cwd)
    }

    /// `/memory engine` (§9).
    pub fn describe(&self, ctx: &ExtensionContext) -> String {
        if let Some(reason) = &self.off_reason {
            return if reason.is_empty() {
                "Memory engine: off inside a memory lane.".to_owned()
            } else {
                format!("Memory engine: off ({reason}).")
            };
        }
        let state = match self.session(ctx, None) {
            Ok(state) => state,
            Err(error) => return format!("Memory engine: {error}"),
        };
        describe_store(&state.store, &state.config)
    }
}

/// `<repo>/skills` of `identity` under the memory `root`, when that directory exists
/// (`memory-surface.md` §10).
pub fn skills_dir_of(root: &Path, identity: &str) -> Option<PathBuf> {
    let skills = MemoryStore::new(root, identity).paths.repo.join("skills");
    skills.is_dir().then_some(skills)
}

/// The data of the persona card for the result of a `memory_apply_patch` call: `Some` when the
/// commit touched a soul file and `memory.soul.edit_notice` is on.
fn soul_card_data(store: &MemoryStore, config: &EngineConfig, details: &Value) -> Option<Value> {
    let sha = details.get("sha").and_then(Value::as_str)?;
    let soul_edit = details.get("soulEdit").and_then(Value::as_bool) == Some(true);
    if !soul_edit || !config.flag("/soul/edit_notice", true) {
        return None;
    }
    let affected: Vec<String> = details
        .get("paths")
        .and_then(Value::as_array)
        .map(|paths| {
            paths
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .filter(|path| crate::soul_paths::touches_soul_path(std::slice::from_ref(path)))
                .collect()
        })
        .unwrap_or_default();
    let subject = store
        .git_ok(&store.paths.repo, &["log", "-1", "--format=%s", sha])
        .map(|text| text.trim().to_owned())
        .unwrap_or_default();
    Some(serde_json::json!({"sha": sha, "subject": subject, "affectedPaths": affected}))
}

/// Completion cards of runs this session started, and the health alert; whether any run finished.
fn notice_runs(
    ctx: &ExtensionContext,
    sender: &maho_ext_api::ExtensionApi,
    state: &Arc<SessionState>,
) -> bool {
    let (finished, alert) = {
        let mut tracker = state.tracker();
        let finished = tracker.take_finished(&state.store);
        let alert = if finished.iter().any(|record| record.outcome.is_failure()) {
            tracker.health(&state.store)
        } else {
            None
        };
        (finished, alert)
    };
    for record in &finished {
        append_card(
            sender,
            crate::cards::REFLECTION_COMPLETION,
            crate::cards::completion_data(record),
        );
        crate::cards::mark_shown(&state.store, &record.run_id);
        if record.outcome.is_failure() {
            ctx.ui.notify(
                &format!(
                    "Memory: reflection run {} ended with {}.",
                    record.run_id, record.outcome
                ),
                NotificationType::Warning,
            );
        }
    }
    if let Some(alert) = alert {
        append_card(sender, crate::cards::HEALTH, alert);
    }
    !finished.is_empty()
}

/// Card the runs this session launched as soon as they finish, also while it sits idle
/// (`memory-surface.md` §11.1). The watch ends with the last unfinished run.
fn watch_runs(
    ctx: &ExtensionContext,
    sender: Option<Arc<maho_ext_api::ExtensionApi>>,
    state: &Arc<SessionState>,
) {
    let Some(sender) = sender else { return };
    if !state.tracker().start_watch() {
        return;
    }
    let ctx = ctx.clone();
    let state = Arc::clone(state);
    tokio::spawn(async move {
        let (_watcher, changed) = match watch_completions(&state.store) {
            Ok(watch) => watch,
            Err(error) => {
                crate::engine::warn(&format!("memory completion watch: {error}"));
                state.tracker().stop_watch();
                return;
            }
        };
        loop {
            let wake = state.turn_started.notified();
            tokio::pin!(wake);
            wake.as_mut().enable();
            // A replaced or reloaded session's calls panic; its successor sums the runs up.
            if state.is_closed() || !context_live(&ctx) {
                state.tracker().stop_watch();
                return;
            }
            if notice_runs(&ctx, &sender, &state) {
                publish_status(&ctx, &state.store);
            }
            if !state.tracker().keep_watching() {
                return;
            }
            tokio::select! {
                _ = changed.notified() => {}
                _ = wake => {}
            }
        }
    });
}

/// Watch the completion records of `store`: the watcher, which reports while it lives, and its signal.
/// A change that happens before anyone waits is kept, so a check after this call misses nothing.
fn watch_completions(
    store: &MemoryStore,
) -> Result<(notify::RecommendedWatcher, Arc<tokio::sync::Notify>), String> {
    use notify::Watcher;
    let dir = store.paths.reflection.join("completions");
    std::fs::create_dir_all(&dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    let changed = Arc::new(tokio::sync::Notify::new());
    let signal = Arc::clone(&changed);
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        // Reading the records is an event too and must not wake the reader.
        if !event.is_ok_and(|event| event.kind.is_access()) {
            signal.notify_one();
        }
    })
    .map_err(|error| error.to_string())?;
    watcher
        .watch(&dir, notify::RecursiveMode::NonRecursive)
        .map_err(|error| error.to_string())?;
    Ok((watcher, changed))
}

/// Publish the footer `memory` status for `store`; a failure keeps the previous value. Commands that
/// commit call this afterwards so the footer follows the change.
pub fn publish_status(ctx: &ExtensionContext, store: &MemoryStore) {
    publish_status_with(ctx, store, None);
}

/// [`publish_status`] with whether the repository has uncommitted changes, when the caller just
/// read its status.
fn publish_status_with(ctx: &ExtensionContext, store: &MemoryStore, dirty: Option<bool>) {
    // The value needs git calls, so it is computed on the blocking pool when a runtime is there;
    // the ticket keeps a slow, older computation from replacing a newer value.
    let ticket = crate::footer_status::ticket();
    let ui = Arc::clone(&ctx.ui);
    let store = store.clone();
    let session = ctx.session_manager.session_id().to_owned();
    let publish = move || {
        let now = jiff::Timestamp::now().as_millisecond();
        match crate::footer_status::status_value(&store, &session, now, dirty) {
            Ok(value) => {
                crate::footer_status::apply_in_order(&session, ticket, || {
                    ui.set_status(crate::footer_status::STATUS_KEY, value.as_deref());
                });
            }
            Err(error) => crate::engine::warn(&format!("memory status: {error}")),
        }
    };
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => drop(handle.spawn_blocking(publish)),
        Err(_) => publish(),
    }
}

/// The launch card of a reserved run.
fn launch_card(
    state: &SessionState,
    session: &str,
    result: &ReservationResult,
) -> (&'static str, Value) {
    let category = state
        .config
        .text("/reflection/category")
        .unwrap_or_else(|| "quick".to_owned());
    let model = crate::reflection_lane::child_model(&state.store, &state.config);
    let journal = crate::reflection_lane::read_journal_state(&state.store, session);
    let backlog = journal
        .total_completed_steps
        .saturating_sub(journal.reflected_completed_steps);
    (
        crate::cards::REFLECTION_LAUNCHED,
        crate::cards::launched_data(
            &result.run,
            &state.store.identity,
            &category,
            model.as_deref(),
            backlog,
        ),
    )
}

fn append_card(sender: &maho_ext_api::ExtensionApi, kind: &str, data: Value) {
    if let Err(error) = sender.append_entry(kind, Some(data)) {
        crate::engine::warn(&format!("memory card {kind}: {}", error.message));
    }
}

/// The newest facts receipt as `<event> at <time> (<detail>)`, or `never`.
pub fn last_facts_run(store: &MemoryStore) -> String {
    crate::receipts::read_journal(&store.paths.runtime)
        .ok()
        .and_then(|log| {
            log.newest(Some("facts"), Some(1)).first().map(|receipt| {
                format!(
                    "{} at {}{}",
                    receipt.event.as_str(),
                    receipt.at,
                    receipt
                        .detail
                        .as_deref()
                        .map(|detail| format!(" ({detail})"))
                        .unwrap_or_default()
                )
            })
        })
        .unwrap_or_else(|| "never".to_owned())
}

/// Identity, store path, HEAD, dirty paths, last facts run, last reflection, reservation.
pub fn describe_store(store: &MemoryStore, config: &EngineConfig) -> String {
    let head = store.head().map_or_else(
        || "no commits".to_owned(),
        |sha| sha.chars().take(12).collect(),
    );
    let dirty = store
        .status_in(&store.paths.repo, &[])
        .map(|entries| {
            if entries.is_empty() {
                "none".to_owned()
            } else {
                entries
                    .into_iter()
                    .map(|entry| entry.path)
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        })
        .unwrap_or_else(|error| error);
    let facts = last_facts_run(store);
    let reflection = crate::reflection_lane::newest_record(store).map_or_else(
        || "never".to_owned(),
        |record| {
            format!(
                "{} ({}) at {}",
                record.outcome, record.run_id, record.finished_at
            )
        },
    );
    format!(
        "Identity: {}\nStore: {}\nHEAD: {head}\nUncommitted: {dirty}\nLast facts run: {facts}\nLast reflection: {reflection}\nReservation: {}",
        store.identity,
        store.paths.repo.display(),
        crate::reflection_lane::reservation_line(store, config)
    )
}

/// `mhc memory run-lane` (§8.4): a handed-off facts extraction first, when given, then the
/// identity's reflection reservation, in the foreground.
pub async fn run_lane_command(
    identity: &str,
    cwd: &Path,
    facts_session: Option<&Path>,
    permissions: ChildPermissions,
) -> Result<Vec<String>, String> {
    if crate::engine::safe_form(identity) != identity {
        return Err(format!("not a memory identity: {identity}"));
    }
    if !git_available() {
        return Err("git is not available".to_owned());
    }
    let env = process_env();
    let root = crate::identity_layout::resolve_memory_root(&env, cwd);
    let store = MemoryStore::new(&root, identity);
    if !store.paths.repo.is_dir() {
        return Ok(Vec::new());
    }
    let view = maho_config::load_native(cwd, &maho_config::process_env()).view;
    let config = EngineConfig::for_identity(&view, identity);
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    let mut lines = Vec::new();
    let run_snapshot = |snapshot: &Path, permissions: ChildPermissions| {
        let model = crate::facts_lane::ProcessModel {
            child: Arc::new(ProcessChild {
                executable: executable.clone(),
                permissions: permissions.clone(),
            }),
            models: config.text("/facts/model").map_or_else(
                || crate::reflection_lane::child_models(&store, &config),
                |model| vec![model],
            ),
            work_dir: store.paths.facts.join(crate::random_ids::random_id()),
            cwd: cwd.to_path_buf(),
            memory_root: store.memory_root(),
            sandbox: crate::sandbox::SandboxMode::from_config(&config),
        };
        let store = store.clone();
        let config = config.clone();
        let snapshot = snapshot.to_path_buf();
        async move {
            let result = crate::facts_lane::run_detached(&store, &config, &snapshot, &model).await;
            let _ignored = std::fs::remove_dir_all(&model.work_dir);
            result
        }
    };
    let mut seen = std::collections::HashSet::new();
    let pending_dir = store.paths.facts_queue.join("pending");
    // An earlier lane of this store may have run the queued snapshot of this launch already.
    if let Some(snapshot) =
        facts_session.filter(|path| path.exists() || !path.starts_with(&pending_dir))
    {
        seen.insert(snapshot.to_path_buf());
        let outcome = run_snapshot(snapshot, permissions.clone()).await?;
        lines.push(outcome.line());
    }
    loop {
        let mut remaining: Vec<PathBuf> = std::fs::read_dir(&pending_dir)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension().and_then(|ext| ext.to_str()) == Some("jsonl")
                    && !seen.contains(path)
            })
            .collect();
        remaining.sort();
        for path in &remaining {
            seen.insert(path.clone());
            // Another session left it: its own restrictions apply, never those of this lane.
            let Some(permissions) = crate::facts_lane::snapshot_permissions(path) else {
                continue;
            };
            match run_snapshot(path, permissions).await {
                Ok(outcome) => lines.push(outcome.line()),
                Err(error) => lines.push(format!("facts {}: {error}", path.display())),
            }
        }
        let store_for_lane = store.clone();
        let config_for_lane = config.clone();
        let executable_for_lane = executable.clone();
        let permissions_for_lane = permissions.clone();
        let reports = tokio::task::spawn_blocking(move || {
            crate::reflection_lane::run_lane(
                &store_for_lane,
                &config_for_lane,
                &ProcessChild {
                    executable: executable_for_lane,
                    permissions: permissions_for_lane,
                },
            )
        })
        .await
        .map_err(|error| error.to_string())??;
        lines.extend(reports.iter().map(RunReport::line));
        // Re-check once for any snapshots queued while the reflection lane ran.
        let more_pending = std::fs::read_dir(&pending_dir)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .any(|path| {
                path.extension().and_then(|ext| ext.to_str()) == Some("jsonl")
                    && !seen.contains(&path)
            });
        if !more_pending {
            break;
        }
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Given an engine created for one directory, when `/doctor` runs in a session of another
    /// directory, then the summary is about that other directory's store.
    #[test]
    fn the_doctor_summary_reads_the_store_of_the_asked_directory() {
        let dir = tempfile::tempdir().expect("dir");
        let (first, second) = (dir.path().join("first"), dir.path().join("second"));
        let view = serde_json::json!({});
        let engine = Engine::new(&second, &view);
        let (store, _) = engine.doctor_store(&first, &view);
        assert_eq!(store.identity, identity_for(&view, &first));
        assert_ne!(store.identity, identity_for(&view, &second));
    }

    /// Given histories whose newest binding is usable, unusable, legacy, missing its identity or
    /// shadowed by look-alike entries, when the session's identity is read, then the newest-first
    /// read of the binding entries agrees with `bound_identity` over every entry, and hands out
    /// only the one binding entry it decides on.
    #[test]
    fn the_session_binding_is_read_from_its_newest_binding_entry_only() {
        let dir = tempfile::tempdir().expect("dir");
        for identity in ["usable-1", "legacy-2"] {
            std::fs::create_dir_all(MemoryStore::new(dir.path(), identity).paths.repo)
                .expect("repo");
        }
        let binding = |kind: &str, data: Value| serde_json::json!({"type": "custom", "customType": kind, "data": data});
        let long = "x".repeat(200);
        let history = vec![
            serde_json::json!({"type": "message", "id": "u1", "message": {"role": "user", "content": long}}),
            binding(
                BINDING_ENTRY_TYPE,
                serde_json::json!({"identity": "usable-1"}),
            ),
            binding(
                LEGACY_BINDING_ENTRY_TYPE,
                serde_json::json!({"identity": "legacy-2"}),
            ),
            binding(
                BINDING_ENTRY_TYPE,
                serde_json::json!({"identity": "no-repo-3"}),
            ),
            binding(BINDING_ENTRY_TYPE, serde_json::json!({"boundAt": 1})),
            binding(
                BINDING_ENTRY_TYPE,
                serde_json::json!({"identity": "usable-1"}),
            ),
            serde_json::json!({"type": "custom_message", "customType": BINDING_ENTRY_TYPE, "data": {"identity": "legacy-2"}}),
            binding("memory-card", serde_json::json!({"identity": "legacy-2"})),
            serde_json::json!({"type": "message", "id": "a1", "message": {"role": "assistant", "content": long}}),
        ];
        let expected = [
            None,
            None,
            Some("usable-1"),
            Some("legacy-2"),
            None,
            None,
            Some("usable-1"),
            Some("usable-1"),
            Some("usable-1"),
            Some("usable-1"),
        ];
        for (len, expected) in expected.into_iter().enumerate() {
            let session = ResidentHistory::new(history[..len].to_vec());
            let entries = maho_ext_api::SessionManager::get_entries(&session)
                .into_iter()
                .map(entry_value)
                .collect::<Vec<_>>();
            let full = bound_identity(entries.iter(), dir.path());
            assert_eq!(full.as_deref(), expected, "history of {len}");
            assert_eq!(session_bound_identity(&session, dir.path()), full);
            let binds = history[..len].iter().any(|entry| {
                entry["type"] == "custom"
                    && (entry["customType"] == BINDING_ENTRY_TYPE
                        || entry["customType"] == LEGACY_BINDING_ENTRY_TYPE)
            });
            assert_eq!(
                session.materialized.load(Ordering::Relaxed),
                usize::from(binds),
                "history of {len}"
            );
        }
    }

    /// Given a checkout with an origin and a path-keyed store, when the engine opens the
    /// directory's store twice, then the adoption check runs on the first open only.
    #[test]
    fn the_adoption_check_runs_once_per_engine() {
        if !git_available() {
            return;
        }
        let root = tempfile::tempdir().expect("root");
        let work = tempfile::tempdir().expect("work");
        let checkout = work.path().join("app");
        std::fs::create_dir_all(&checkout).expect("checkout");
        for args in [
            vec!["init", "-q"],
            vec!["remote", "add", "origin", "git@example.com:team/app.git"],
        ] {
            let status = std::process::Command::new("git")
                .args(&args)
                .current_dir(&checkout)
                .status()
                .expect("git");
            assert!(status.success(), "git {args:?}");
        }
        let legacy = crate::engine::derive_identity(&checkout, &crate::engine::FsLayoutProbe);
        let old = MemoryStore::new(root.path(), &legacy);
        old.open().expect("open");
        let view = serde_json::json!({});
        let mut engine = Engine::new(&checkout, &view);
        engine.root = root.path().to_path_buf();
        engine.off_reason = None;
        let (store, _) = engine.store_for("s1").expect("store");
        assert_ne!(store.identity, legacy);
        assert_eq!(crate::adoption::read_ledger(&store).len(), 1);
        let guard = old.writer_lock("test").expect("lock");
        crate::engine::write_atomic(&old.paths.repo.join("notes/later.md"), b"later\n")
            .expect("write");
        old.commit_paths(&["notes/later.md".to_owned()], "test: later")
            .expect("commit");
        drop(guard);
        let (again, _) = engine.store_for("s2").expect("store");
        assert_eq!(again.identity, store.identity);
        assert_eq!(crate::adoption::read_ledger(&again).len(), 1);
    }

    /// Given a cached session, when its identity is read, then the cached store's identity is used
    /// and no session entry is read.
    #[test]
    fn a_cached_session_identity_reads_no_entries() {
        let dir = tempfile::tempdir().expect("dir");
        let view = serde_json::json!({});
        let engine = Engine::new(dir.path(), &view);
        let bound = MemoryStore::new(dir.path(), "cached-identity-1");
        let state = Arc::new(SessionState {
            config: EngineConfig::for_identity(&view, &bound.identity),
            store: bound,
            reminders: Mutex::default(),
            reported_omitted: AtomicBool::new(false),
            warned_size: AtomicBool::new(false),
            settles: AtomicU64::new(0),
            turn_generation: AtomicU64::new(0),
            turn_started: tokio::sync::Notify::new(),
            tracker: Mutex::default(),
            committed: Mutex::default(),
        });
        engine
            .sessions
            .lock()
            .expect("sessions")
            .insert("s1".to_owned(), state);
        let session = ResidentHistory::new(vec![serde_json::json!({
            "type": "custom",
            "customType": BINDING_ENTRY_TYPE,
            "data": {"identity": "other-2"},
        })]);
        assert_eq!(engine.identity_of(&session), "cached-identity-1");
        assert_eq!(session.materialized.load(Ordering::Relaxed), 0);
    }

    /// Given a session bound to an identity other than its directory's, when it runs `/doctor`,
    /// then the memory line is about the bound store; an unbound session gets the directory's.
    #[test]
    fn the_doctor_summary_follows_the_session_binding() {
        let dir = tempfile::tempdir().expect("dir");
        let view = serde_json::json!({});
        let engine = Engine::new(dir.path(), &view);
        let bound = MemoryStore::new(dir.path(), "bound-elsewhere-1234");
        let state = Arc::new(SessionState {
            config: EngineConfig::for_identity(&view, &bound.identity),
            store: bound,
            reminders: Mutex::default(),
            reported_omitted: AtomicBool::new(false),
            warned_size: AtomicBool::new(false),
            settles: AtomicU64::new(0),
            turn_generation: AtomicU64::new(0),
            turn_started: tokio::sync::Notify::new(),
            tracker: Mutex::default(),
            committed: Mutex::default(),
        });
        engine
            .sessions
            .lock()
            .expect("sessions")
            .insert("s1".to_owned(), state);
        assert!(engine.binds("s1"));
        assert_eq!(
            engine.doctor_target(dir.path(), "s1").0.identity,
            "bound-elsewhere-1234"
        );
        assert!(!engine.binds("s2"));
        assert_eq!(
            engine.doctor_target(dir.path(), "s2").0.identity,
            identity_for(&view, dir.path())
        );
    }

    fn entries() -> Vec<Value> {
        vec![
            serde_json::json!({"type": "message", "id": "u1", "message": {"role": "user", "content": "We decided to deploy on Fridays."}}),
            serde_json::json!({"type": "message", "id": "a1", "message": {"role": "assistant", "content": [{"type": "text", "text": "Noted."}]}}),
        ]
    }

    /// Given a watch on the completion records, when a run records its completion, then the watch
    /// signals it, and reading the records does not signal again.
    #[tokio::test]
    async fn a_recorded_completion_wakes_the_watch_and_reading_it_does_not() {
        let dir = tempfile::tempdir().expect("dir");
        let store = MemoryStore::new(dir.path(), "watched-1234");
        let (_watcher, changed) = watch_completions(&store).expect("watch");
        let record = store.paths.reflection.join("completions/run-1.json");
        crate::engine::write_atomic(&record, b"{}").expect("record");
        tokio::time::timeout(Duration::from_secs(30), changed.notified())
            .await
            .expect("the completion wakes the watch");
        assert!(record.exists());
    }

    /// Given an idle timer that has begun to wait, when a turn begins, then the timer ends and lets
    /// go of what it holds instead of sleeping out the idle time.
    #[tokio::test(start_paused = true)]
    async fn a_new_turn_releases_the_idle_timer_it_outdates() {
        let dir = tempfile::tempdir().expect("dir");
        let view = serde_json::json!({});
        let store = MemoryStore::new(dir.path(), "proj-12345678");
        let state = SessionState {
            config: EngineConfig::for_identity(&view, &store.identity),
            store,
            reminders: Mutex::default(),
            reported_omitted: AtomicBool::new(false),
            warned_size: AtomicBool::new(false),
            settles: AtomicU64::new(0),
            turn_generation: AtomicU64::new(0),
            turn_started: tokio::sync::Notify::new(),
            tracker: Mutex::default(),
            committed: Mutex::default(),
        };
        let idle = Duration::from_secs(1800);
        let started = tokio::time::Instant::now();
        let (stayed, ()) = tokio::join!(state.stays_idle(0, idle), async { state.begin_turn() });
        assert!(!stayed);
        assert!(!state.stays_idle(0, idle).await, "already outdated");
        assert_eq!(started.elapsed(), Duration::ZERO);
        assert!(state.stays_idle(1, idle).await);
        assert_eq!(started.elapsed(), idle);
    }

    #[test]
    fn shutdown_hands_unextracted_facts_to_a_detached_lane_without_a_model() {
        let dir = tempfile::tempdir().expect("dir");
        let store = MemoryStore::new(dir.path(), "proj-12345678");
        store.open().expect("open");
        let view = serde_json::json!({"memory": {"dream": {"enabled": false}}});
        let config = EngineConfig::for_identity(&view, &store.identity);
        let launch = shutdown_handoff(
            &store,
            &config,
            dir.path(),
            "s1",
            &entries(),
            None,
            ChildPermissions::default(),
        )
        .expect("a hand-off");
        let snapshot = launch.facts_session.clone().expect("facts session");
        assert!(snapshot.is_file());
        let args: Vec<String> = launch
            .args()
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            &args[..4],
            ["memory", "run-lane", "--identity", "proj-12345678"]
        );
        assert!(args.iter().any(|arg| arg == "--facts-session"));
        let head = store.head();
        assert_eq!(store.head(), head, "the hand-off commits nothing itself");
    }

    #[test]
    fn shutdown_with_nothing_new_launches_nothing() {
        let dir = tempfile::tempdir().expect("dir");
        let store = MemoryStore::new(dir.path(), "proj-12345678");
        store.open().expect("open");
        let view = serde_json::json!({"memory": {"dream": {"enabled": false}}});
        let config = EngineConfig::for_identity(&view, &store.identity);
        assert_eq!(
            shutdown_handoff(
                &store,
                &config,
                dir.path(),
                "s1",
                &[],
                None,
                ChildPermissions::default()
            ),
            None
        );
    }

    fn denied_role() -> Arc<SessionRole> {
        let role = Arc::new(SessionRole::default());
        role.deny_memory_writes();
        role
    }

    #[test]
    fn m6_only_a_recall_only_binding_carries_the_denial_marker() {
        // Given one store and two engines, one recall-only
        let dir = tempfile::tempdir().expect("dir");
        let store = MemoryStore::new(dir.path(), "proj-12345678");
        let view = serde_json::json!({});
        let denied = Engine::new(dir.path(), &view).with_role(denied_role());
        let open = Engine::new(dir.path(), &view);
        // When each builds the data of a binding entry
        let marked = denied.binding_entry_data(&store);
        let plain = open.binding_entry_data(&store);
        // Then only the recall-only binding is marked, and both name the identity
        assert_eq!(marked["memoryWrite"], "deny");
        assert!(plain.get("memoryWrite").is_none());
        assert_eq!(marked["identity"], "proj-12345678");
        assert_eq!(plain["identity"], "proj-12345678");
    }

    #[test]
    fn m8_a_recall_only_engine_gates_every_lane_hook() {
        // Given a recall-only engine and an unrestricted one
        let dir = tempfile::tempdir().expect("dir");
        let view = serde_json::json!({});
        let denied = Engine::new(dir.path(), &view).with_role(denied_role());
        let open = Engine::new(dir.path(), &view);
        // When / Then: settle, compaction and shutdown hand-offs are closed for the first only
        assert!(!denied.lanes_allowed());
        assert!(open.lanes_allowed());
    }

    /// Issue #36: a `--no-session` run has no session file and starts no lane.
    #[test]
    fn only_a_saved_session_runs_the_lanes() {
        let dir = tempfile::tempdir().expect("dir");
        let view = serde_json::json!({});
        let engine = Engine::new(dir.path(), &view);
        let mut session = ResidentHistory::new(Vec::new());
        assert!(!engine.lanes_run_for(&session));
        session.file = Some(dir.path().join("s1.jsonl"));
        assert!(engine.lanes_run_for(&session));
        let denied = Engine::new(dir.path(), &view).with_role(denied_role());
        assert!(!denied.lanes_run_for(&session));
        // A child of an unsaved run has a file of its own, and its lanes stay closed all the same.
        let sender = Arc::new(maho_ext_api::ExtensionApi::new(
            maho_ext_api::LoadedExtension::new(
                "<memory-test>",
                dir.path().to_path_buf(),
                maho_ext_api::SourceInfo::default(),
            ),
            maho_ext_api::ExtensionSessionProfile::default(),
            maho_ext_api::EventBus::default(),
            maho_ext_api::ExtensionRuntime::default(),
        ));
        engine.attach_sender(Arc::clone(&sender));
        assert!(engine.lanes_run_for(&session), "a child of a saved session");
        sender.set_flag(
            maho_ext_api::NO_MEMORY_LANES_FLAG,
            maho_ext_api::FlagValue::Boolean(true),
        );
        assert!(!engine.lanes_run_for(&session));
    }

    #[test]
    fn resetting_notices_lets_the_next_projection_warn_again() {
        let dir = tempfile::tempdir().expect("dir");
        let engine = Engine::new(dir.path(), &serde_json::json!({}));
        let store = MemoryStore::new(dir.path(), "proj-12345678");
        let state = Arc::new(SessionState {
            config: EngineConfig::default(),
            store,
            reminders: Mutex::new(RemindersState {
                emitted_key: Some("dirty".to_owned()),
            }),
            reported_omitted: AtomicBool::new(true),
            warned_size: AtomicBool::new(true),
            settles: AtomicU64::new(0),
            turn_generation: AtomicU64::new(0),
            turn_started: tokio::sync::Notify::new(),
            tracker: Mutex::default(),
            committed: Mutex::default(),
        });
        engine
            .sessions
            .lock()
            .expect("sessions")
            .insert("s1".to_owned(), Arc::clone(&state));
        engine.reset_projection_notices("s1");
        assert!(!state.warned_size.load(Ordering::Relaxed));
        assert!(!state.reported_omitted.load(Ordering::Relaxed));
        assert_eq!(
            *state.reminders.lock().expect("reminders"),
            RemindersState::default()
        );
    }

    #[test]
    fn the_committed_files_are_read_again_only_after_head_moves() {
        let dir = tempfile::tempdir().expect("dir");
        let store = MemoryStore::new(dir.path(), "proj-12345678");
        store.open().expect("open");
        let state = SessionState {
            config: EngineConfig::default(),
            store,
            reminders: Mutex::default(),
            reported_omitted: AtomicBool::new(false),
            warned_size: AtomicBool::new(false),
            settles: AtomicU64::new(0),
            turn_generation: AtomicU64::new(0),
            turn_started: tokio::sync::Notify::new(),
            tracker: Mutex::default(),
            committed: Mutex::default(),
        };
        let first = state.committed_files().expect("files");
        let second = state.committed_files().expect("files");
        assert!(Arc::ptr_eq(&first, &second));
        std::fs::create_dir_all(state.store.paths.repo.join("notes")).expect("notes");
        std::fs::write(
            state.store.paths.repo.join("notes/a.md"),
            "---\ndescription: a\n---\nbody\n",
        )
        .expect("note");
        state
            .store
            .commit_paths(&["notes/a.md".to_owned()], "memory: add notes/a.md")
            .expect("commit");
        let third = state.committed_files().expect("files");
        assert!(third.iter().any(|file| file.path == "notes/a.md"));
        assert_eq!(*third, state.store.committed_files().expect("files"));
    }

    #[test]
    fn the_recall_corpus_is_reused_until_head_moves() {
        let dir = tempfile::tempdir().expect("dir");
        let store = MemoryStore::new(dir.path(), "proj-12345678");
        store.open().expect("open");
        let state = SessionState {
            config: EngineConfig::default(),
            store,
            reminders: Mutex::default(),
            reported_omitted: AtomicBool::new(false),
            warned_size: AtomicBool::new(false),
            settles: AtomicU64::new(0),
            turn_generation: AtomicU64::new(0),
            turn_started: tokio::sync::Notify::new(),
            tracker: Mutex::default(),
            committed: Mutex::default(),
        };
        let first = state.recall_corpus().expect("corpus 1");
        let second = state.recall_corpus().expect("corpus 2");
        assert!(Arc::ptr_eq(&first, &second));

        std::fs::create_dir_all(state.store.paths.repo.join("notes")).expect("notes");
        std::fs::write(
            state.store.paths.repo.join("notes/fresh.md"),
            "---\ndescription: fresh\n---\nbody with unique token zephyr\n",
        )
        .expect("note");
        state
            .store
            .commit_paths(&["notes/fresh.md".to_owned()], "memory: add notes/fresh.md")
            .expect("commit");
        let third = state.recall_corpus().expect("corpus 3");
        assert!(!Arc::ptr_eq(&first, &third));
        assert!(
            third
                .documents()
                .iter()
                .any(|doc| doc.path == "notes/fresh.md")
        );

        // A commit made by an external `git` process must also invalidate `SessionState::recall_corpus`.
        std::fs::write(
            state.store.paths.repo.join("notes/external.md"),
            "---\ndescription: external\n---\nbody from external process\n",
        )
        .expect("external note");
        let add = std::process::Command::new("git")
            .current_dir(&state.store.paths.repo)
            .args(["add", "notes/external.md"])
            .status()
            .expect("git add");
        assert!(add.success());
        let commit = std::process::Command::new("git")
            .current_dir(&state.store.paths.repo)
            .args([
                "-c",
                "user.name=External",
                "-c",
                "user.email=external@example.invalid",
                "commit",
                "-q",
                "--no-verify",
                "-m",
                "external commit",
            ])
            .status()
            .expect("git commit");
        assert!(commit.success());

        let fourth = state.recall_corpus().expect("corpus 4");
        assert!(!Arc::ptr_eq(&third, &fourth));
        assert!(
            fourth
                .documents()
                .iter()
                .any(|doc| doc.path == "notes/external.md")
        );
    }

    #[test]
    fn a_reflection_launch_carries_no_facts_session() {
        let launch = LaneLaunch {
            identity: "proj-12345678".to_owned(),
            cwd: PathBuf::from("/tmp/p"),
            facts_session: None,
            permissions: ChildPermissions::default(),
        };
        let args: Vec<String> = launch
            .args()
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "memory",
                "run-lane",
                "--identity",
                "proj-12345678",
                "--cwd",
                "/tmp/p"
            ]
        );
    }

    /// F4 follow-up: the detached lane carries the session's `--exclude-tools` and permission
    /// mode, so its model sessions never get a tool the session excluded.
    #[test]
    fn a_lane_launch_carries_the_session_exclusions_and_permission_mode() {
        let launch = LaneLaunch {
            identity: "proj-12345678".to_owned(),
            cwd: PathBuf::from("/tmp/p"),
            facts_session: Some(PathBuf::from("/tmp/f.jsonl")),
            permissions: ChildPermissions {
                preset: Some("read-only".to_owned()),
                rules: Some("bash=deny".to_owned()),
                exclude_tools: vec!["computer".to_owned(), "computer_*".to_owned()],
                ..ChildPermissions::default()
            },
        };
        let args: Vec<String> = launch
            .args()
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            &args[6..],
            [
                "--facts-session",
                "/tmp/f.jsonl",
                "--exclude-tools",
                "computer,computer_*",
                "--permission-preset",
                "read-only",
                "--permission",
                "bash=deny"
            ]
        );
    }

    /// The engine reads the mode from the runtime of the sender it was handed, live, and keeps
    /// nothing when no sender is attached.
    #[test]
    fn lanes_read_the_permission_mode_of_the_attached_session() {
        let dir = tempfile::tempdir().expect("dir");
        let engine = Engine::new(dir.path(), &serde_json::json!({}));
        assert_eq!(engine.lane_permissions(), ChildPermissions::default());
        let sender = Arc::new(maho_ext_api::ExtensionApi::new(
            maho_ext_api::LoadedExtension::new(
                "<memory-test>",
                dir.path().to_path_buf(),
                maho_ext_api::SourceInfo::default(),
            ),
            maho_ext_api::ExtensionSessionProfile::default(),
            maho_ext_api::EventBus::default(),
            maho_ext_api::ExtensionRuntime::default(),
        ));
        sender.runtime.set_flag(
            "permission-preset",
            maho_ext_api::FlagValue::String("read-only".into()),
        );
        engine.attach_sender(Arc::clone(&sender));
        assert_eq!(
            engine.lane_permissions().preset.as_deref(),
            Some("read-only")
        );
        sender.runtime.set_flag(
            "permission-preset",
            maho_ext_api::FlagValue::String("ask".into()),
        );
        assert_eq!(engine.lane_permissions().preset.as_deref(), Some("ask"));
    }

    #[test]
    fn a_soul_edit_gets_a_persona_card_unless_the_notice_is_off() {
        let dir = tempfile::tempdir().expect("dir");
        let store = MemoryStore::new(dir.path(), "proj-12345678");
        store.open().expect("open");
        let sha = store.head().expect("head");
        let details = serde_json::json!({
            "sha": sha,
            "soulEdit": true,
            "paths": ["system/persona.md", "notes/build.md"],
        });
        let data = soul_card_data(&store, &EngineConfig::default(), &details).expect("a card");
        assert_eq!(data["sha"], sha);
        assert_eq!(data["subject"], crate::engine::SEED_COMMIT_SUBJECT);
        assert_eq!(
            data["affectedPaths"],
            serde_json::json!(["system/persona.md"])
        );

        let off = serde_json::json!({"memory": {"soul": {"edit_notice": false}}});
        let config = EngineConfig::for_identity(&off, &store.identity);
        assert_eq!(soul_card_data(&store, &config, &details), None);

        let plain = serde_json::json!({"sha": sha, "soulEdit": false, "paths": ["notes/a.md"]});
        assert_eq!(
            soul_card_data(&store, &EngineConfig::default(), &plain),
            None
        );
    }

    #[test]
    fn the_memory_repo_skills_directory_is_offered_once_it_exists() {
        let dir = tempfile::tempdir().expect("dir");
        let store = MemoryStore::new(dir.path(), "proj-12345678");
        assert_eq!(skills_dir_of(dir.path(), "proj-12345678"), None);
        store.open().expect("open");
        let skills = skills_dir_of(dir.path(), "proj-12345678").expect("a skills directory");
        assert_eq!(skills, store.paths.repo.join("skills"));
        assert!(skills.join("memory-discipline").join("SKILL.md").is_file());
        assert_eq!(skills_dir_of(dir.path(), "other-00000000"), None);
    }

    fn settle_state(dir: &Path, view: &Value) -> Arc<SessionState> {
        let store = MemoryStore::new(dir, "proj-12345678");
        store.open().expect("open");
        Arc::new(SessionState {
            config: EngineConfig::for_identity(view, &store.identity),
            store,
            reminders: Mutex::default(),
            reported_omitted: AtomicBool::new(false),
            warned_size: AtomicBool::new(false),
            settles: AtomicU64::new(0),
            turn_generation: AtomicU64::new(0),
            turn_started: tokio::sync::Notify::new(),
            tracker: Mutex::default(),
            committed: Mutex::default(),
        })
    }

    /// Given two identical stores, when one settles inline and the other through the blocking
    /// pool, then each settle reserves the same run (or none) and the entries come back as given.
    #[tokio::test(flavor = "current_thread")]
    async fn a_reflection_settle_on_the_blocking_pool_matches_the_inline_one() {
        let view = serde_json::json!({"memory": {"reflection": {"trigger": {"step_count": 1}}}});
        let (inline_dir, pooled_dir) = (
            tempfile::tempdir().expect("dir"),
            tempfile::tempdir().expect("dir"),
        );
        let inline = settle_state(inline_dir.path(), &view);
        let pooled = settle_state(pooled_dir.path(), &view);
        let outline = |settled: Result<Option<ReservationResult>, String>| {
            settled
                .map(|reserved| reserved.map(|result| (result.status, result.run.request.trigger)))
        };
        let mut reserved = Vec::new();
        for _ in 0..2 {
            let expected = crate::reflection_lane::on_settled(
                &inline.store,
                &inline.config,
                "s1",
                &entries(),
                None,
            );
            let (settled, returned) =
                settle_reflection(Arc::clone(&pooled), "s1".to_owned(), entries().into(), None)
                    .await;
            assert_eq!(returned, entries().into());
            let settled = outline(settled);
            assert_eq!(settled, outline(expected));
            reserved.push(matches!(settled, Ok(Some(_))));
        }
        assert_eq!(
            reserved,
            [true, false],
            "the first settle reserves, the second does not"
        );
    }

    /// Given a step that panics on the blocking pool, when the settle awaits it, then the panic
    /// reaches the settle as it would have inline.
    #[tokio::test(flavor = "current_thread")]
    #[should_panic(expected = "settle step failed")]
    async fn a_panic_on_the_blocking_pool_is_raised_again_in_the_settle() {
        crate::facts_lane::off_runtime::<()>(|| panic!("settle step failed")).await;
    }

    /// Given one settle's history, when its steps use it, then the session is read once, and read
    /// again only after a step took it without handing it back.
    #[test]
    fn a_settle_reads_the_history_once_unless_a_step_kept_it() {
        let mut reads = 0;
        let mut history = SettleHistory::new(|| {
            reads += 1;
            entries()
        });
        assert_eq!(history.snapshot(), entries());
        let taken = history.take();
        assert_eq!(taken, entries());
        history.restore(taken);
        assert_eq!(history.take(), entries());
        assert_eq!(history.take(), entries());
        drop(history);
        assert_eq!(reads, 2);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stays_idle_exits_immediately_on_shutdown_and_releases_state() {
        let dir = tempfile::tempdir().expect("dir");
        let store = MemoryStore::new(dir.path(), "idle-shutdown-1234");
        let state = Arc::new(SessionState {
            store,
            config: EngineConfig::default(),
            reminders: Mutex::default(),
            reported_omitted: AtomicBool::new(false),
            warned_size: AtomicBool::new(false),
            settles: AtomicU64::new(0),
            turn_generation: AtomicU64::new(1),
            turn_started: tokio::sync::Notify::new(),
            tracker: Mutex::default(),
            committed: Mutex::default(),
        });
        let weak = Arc::downgrade(&state);
        let worker_state = Arc::clone(&state);
        let task = tokio::spawn(async move {
            worker_state
                .stays_idle(1, Duration::from_secs(30 * 60))
                .await
        });
        tokio::task::yield_now().await;
        state.shutdown();
        drop(state);
        let stayed_idle = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("stays_idle exited promptly on shutdown")
            .expect("task joined");
        assert!(!stayed_idle);
        assert_eq!(weak.strong_count(), 0);
    }

    /// The lane that finds a queued snapshot is not the one its session launched.
    #[test]
    fn a_queued_snapshot_keeps_the_permissions_of_its_session() {
        let dir = tempfile::tempdir().expect("tmp");
        let store = MemoryStore::new(dir.path(), "permissions");
        let permissions = ChildPermissions {
            preset: Some("read-only".to_owned()),
            exclude_tools: vec!["bash".to_owned()],
            no_mcp: true,
            ..ChildPermissions::default()
        };
        let entries: Vec<Value> = [("user", "u1"), ("assistant", "a1")]
            .into_iter()
            .map(|(role, id)| {
                serde_json::json!({
                    "type": "message",
                    "id": id,
                    "message": {"role": role, "content": "the build host is quiet at night"},
                })
            })
            .collect();
        let snapshot = crate::facts_lane::prepare_detached(
            &store,
            &EngineConfig::default(),
            "restricted",
            &entries,
            &permissions,
        )
        .expect("snapshot")
        .expect("pending turns");
        assert_eq!(
            crate::facts_lane::snapshot_permissions(&snapshot),
            Some(permissions)
        );
        std::fs::write(&snapshot, "{\"type\":\"session\",\"id\":\"old\"}\n").expect("old");
        assert_eq!(crate::facts_lane::snapshot_permissions(&snapshot), None);
    }

    #[test]
    fn shutdown_handoff_reserves_due_dream_on_early_close() {
        let dir = tempfile::tempdir().expect("dir");
        let store = MemoryStore::new(dir.path(), "early-dream-1234");
        store.open().expect("open");
        let config = EngineConfig::for_identity(
            &serde_json::json!({
                "memory": {
                    "facts": { "enabled": false },
                    "reflection": { "enabled": true },
                    "dream": {
                        "enabled": true,
                        "shutdown_launch": true,
                        "min_interval_hours": 0
                    }
                }
            }),
            &store.identity,
        );
        let launch = shutdown_handoff(
            &store,
            &config,
            dir.path(),
            "early-close-session",
            &entries(),
            None,
            ChildPermissions::default(),
        );
        let launch = launch.expect("due dream is reserved and scheduled on early close");
        assert_eq!(launch.identity, store.identity);
        assert!(launch.facts_session.is_none());
        assert!(
            std::fs::read_dir(&store.paths.reflection)
                .expect("reflection dir")
                .next()
                .is_some(),
            "dream reservation persisted on disk"
        );
    }

    #[test]
    fn handoff_worker_serializes_in_order_and_drains() {
        let dir = tempfile::tempdir().expect("dir");
        let store = MemoryStore::new(dir.path(), "handoff-order-1234");
        store.open().expect("open");
        let config = EngineConfig::for_identity(
            &serde_json::json!({
                "memory": {
                    "facts": { "enabled": false },
                    "reflection": { "enabled": false },
                    "dream": { "enabled": false }
                }
            }),
            &store.identity,
        );
        let worker: &'static HandoffWorker = Box::leak(Box::new(HandoffWorker::new()));
        for idx in 0..8 {
            worker.enqueue(ShutdownHandoffJob {
                root: dir.path().to_path_buf(),
                identity: store.identity.clone(),
                config: config.clone(),
                cwd: dir.path().to_path_buf(),
                session: format!("sess-{idx}"),
                entries: Vec::new(),
                sessions_dir: None,
                permissions: ChildPermissions::default(),
            });
        }
        worker.drain();
        let state = worker
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(state.queue.is_empty());
        assert!(!state.in_flight);
    }
}
