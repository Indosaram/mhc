//! The task manager: starts children in the foreground or background under a concurrency limit,
//! persists their state, waits for and retrieves results, cancels, and resumes a finished task in
//! its own session. Design ported from the oh-my-pi task model (executor + async job delivery +
//! `parallel.ts` semaphore + `restore.ts` follow-up turns), adapted to process children.
use crate::agents::AgentDefinition;
use crate::child_model_scope::{ChildModelScopeUnknownError, child_model_scope};
use crate::credentials::{
    CredentialFailure, annotate, classify, describe_exhausted_chain, refusal_detail, refusal_of,
    split_model, tail_chars,
};
use crate::ids::{IdAllocator, name_from_task, unknown_task};
use crate::isolation::{IsolationOverrides, TaskObserver, WorkspaceIsolation};
use crate::models::{FallbackPlan, ModelChoice, resolve_without};
use crate::record::{
    ChildProcess, MODEL_CHAIN_EXHAUSTED, ModelRefusal, OWED_BY_CALL, OwnerKind, PendingMessage,
    RefusalReason, StateDir, TaskRecord, TaskStatus, is_task_child, now_ms, reconcile,
};
use crate::runner::{CancelToken, RunOutcome, RunSpec, StallWatch, TaskRunner};
use crate::settings::TaskSettings;
use crate::steering::{
    ACT_ON_RECEIVED, Admission, RunEnd, Transcript, last_run_end, read_transcript, session_file,
};
use crate::summary::format_result;
use crate::transport::SettledBatcher;
use crate::usage::{REFRESH_INTERVAL, UsageTracker};
use maho_config::allowed_providers::{allowed_providers_refusal, is_provider_allowed};
use maho_ext_api::{ChildPermissions, MessageDeliveryReceipt};
use maho_lsp::hooks::{HookChain, Mutation};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Follow-up message of a resume that names none.
pub const DEFAULT_RESUME_PROMPT: &str =
    "Continue the task where you stopped and finish it. Reply with the final result.";

/// How often a re-attached child (started by an ended process of this session) is checked for
/// exit. Children started here are awaited without polling.
const REATTACH_CHECK: Duration = Duration::from_secs(1);

/// The `activity` of a cancelled run whose child has not ended yet.
const STOPPING: &str = "stopping";

/// Called with the record and its `<task-result>` envelope when a background run settles.
pub type SettledCallback = Arc<dyn Fn(&TaskRecord, &str) + Send + Sync>;

/// Resolves once the delivery that reports a settled run has been handed over.
pub type SettledAck = tokio::sync::oneshot::Receiver<()>;

/// Like [`SettledCallback`], but hands back the [`SettledAck`] the settle waits for before waking
/// its waiters, so a transport can batch results without blocking a runtime thread.
pub type SettledAckCallback = Arc<dyn Fn(&TaskRecord, &str) -> SettledAck + Send + Sync>;

/// Sends the parent a notice about a running background task and hands back its receipt.
pub(crate) type StalledCallback =
    Arc<dyn Fn(&TaskRecord, &str) -> MessageDeliveryReceipt + Send + Sync>;

/// Told about a task record this manager wrote (status, pid, counters, a new run) and once more when a
/// settled run finished its delivery. Listeners run on the writing thread with no manager lock held;
/// a listener only schedules work (wakes a task, republishes a value) and never blocks.
pub type RecordListener = Arc<dyn Fn(&TaskRecord) + Send + Sync>;

/// A plain "something may have changed" wake callback (activity sources, scheduler saves).
pub type ChangeListener = Arc<dyn Fn() + Send + Sync>;

/// A notice to the parent kept back while its session is held; it reports whether it was sent.
pub type HeldNotice = Box<dyn FnOnce() -> Result<(), String> + Send>;

/// Reads a session's current permission mode and tool exclusions for the children it starts.
pub type PermissionSource = Arc<dyn Fn() -> ChildPermissions + Send + Sync>;

/// Reads the `task.allowedProviders` a session holds its launches to (`None` = every provider).
pub type AllowedProvidersSource = Arc<dyn Fn() -> Option<Vec<String>> + Send + Sync>;

/// Reads the `provider/id` models with usable credentials of a session that starts tasks. Under a
/// `task.allowedProviders` list it is read at each launch, resume and run, so it must report the
/// credentials as they are then (a login made since the session started included).
pub type AvailableModelsSource = Arc<dyn Fn() -> Vec<String> + Send + Sync>;

pub struct TaskManagerOptions {
    pub state: StateDir,
    pub settings: TaskSettings,
    pub runner: Arc<dyn TaskRunner>,
    pub isolation: Option<Arc<dyn WorkspaceIsolation>>,
    pub observers: Vec<Arc<dyn TaskObserver>>,
    /// Post-run hooks over the files a child changed (e.g. LSP diagnostics).
    pub hooks: HookChain,
    /// Depth of the process that owns this manager.
    pub depth: u32,
}

/// A new task.
#[derive(Clone, Debug)]
pub struct SpawnRequest {
    pub agent: AgentDefinition,
    pub task: String,
    /// Shared background prepended to the task.
    pub context: Option<String>,
    pub name: Option<String>,
    pub choice: ModelChoice,
    pub cwd: PathBuf,
    pub background: bool,
    pub isolated: bool,
    /// Team (or other grouping) recorded on the task.
    pub group: Option<String>,
    /// Pane preference recorded on the task (`None` = observer default).
    pub pane: Option<bool>,
    /// Skip the background-delivery callback for this task.
    pub quiet: bool,
    /// Session that spawns the task (recorded for ownership checks).
    pub owner_session: Option<String>,
    /// Root session of the spawning session.
    pub root_session: Option<String>,
    /// The feature that starts the task (`None` = a plain `task` call).
    pub owner_kind: Option<OwnerKind>,
    /// The optional `task` parameters of task-integration.md §9.
    pub options: TaskOptions,
}

/// Optional parts of a [`SpawnRequest`] (the `task` tool's `description`, `task_summary`,
/// `load_skills`, `tools`, `apply` and `merge` parameters).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TaskOptions {
    /// One-line description recorded instead of the first line of the task.
    pub description: Option<String>,
    /// Very short label for tight spaces.
    pub task_summary: Option<String>,
    /// Tool allowlist of the child, already reconciled with the agent definition.
    pub tools: Option<Vec<String>>,
    /// The `load_skills` block prepended to the first prompt (materialized once at spawn).
    pub skill_prefix: String,
    /// Per-task isolation overrides.
    pub isolation: IsolationOverrides,
    /// Variables added to the child's environment, on every run of the task.
    pub env: std::collections::BTreeMap<String, String>,
    /// The child's session id, for a session file the caller already wrote (`None` = a new one).
    pub session_id: Option<String>,
}

/// Longest kept `description`, in characters.
pub const DESCRIPTION_CHARS: usize = 120;
/// Longest kept `task_summary`, in characters.
pub const SUMMARY_CHARS: usize = 60;

/// Longest description taken from a `task_summary`, in characters, ellipsis included
/// (delegation-defaults.md §3.2).
pub const SUMMARY_DESCRIPTION_CHARS: usize = 80;

/// `text` trimmed and cut to `max` characters; `None` when empty.
fn clipped(text: Option<&str>, max: usize) -> Option<String> {
    text.map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| text.chars().take(max).collect())
}

/// The description a task is recorded with: the `description` parameter, else the `task_summary`
/// (cut with an ellipsis past [`SUMMARY_DESCRIPTION_CHARS`]), else the first line of the task.
fn describe(options: &TaskOptions, task: &str) -> String {
    if let Some(description) = clipped(options.description.as_deref(), DESCRIPTION_CHARS) {
        return description;
    }
    if let Some(summary) = clipped(options.task_summary.as_deref(), usize::MAX) {
        if summary.chars().count() <= SUMMARY_DESCRIPTION_CHARS {
            return summary;
        }
        let mut cut: String = summary
            .chars()
            .take(SUMMARY_DESCRIPTION_CHARS - 1)
            .collect();
        cut.push('\u{2026}');
        return cut;
    }
    task.lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(DESCRIPTION_CHARS)
        .collect()
}

struct Live {
    cancel: CancelToken,
    /// Set for a run that an ended process started: no runner here ends its child.
    followed: Option<Arc<Followed>>,
    done: tokio::sync::watch::Receiver<bool>,
    /// Distinguishes launches of the same id (a settled run must not remove its successor).
    generation: u64,
}

/// The child of a re-attached run.
struct Followed {
    record: TaskRecord,
    /// Held while the child is told to end, so that the end that follows counts as a cancel.
    ending: Mutex<()>,
}

static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A steering delivery written into a running child's inbox, kept until the run settles.
#[derive(Clone, Debug)]
pub(crate) struct WrittenSteer {
    pub path: PathBuf,
    pub message: PendingMessage,
}

pub struct TaskManager {
    options: TaskManagerOptions,
    ids: Mutex<IdAllocator>,
    live: Mutex<HashMap<String, Live>>,
    /// Serializes record writes so the pending list is never lost to a concurrent save.
    io: Mutex<()>,
    /// Tasks with a `task_send` or cancel in progress.
    busy: Mutex<std::collections::HashSet<String>>,
    /// Live tasks being cancelled, with the reason to record.
    cancelling: Mutex<HashMap<String, Option<String>>>,
    /// Steering deliveries written per task during its current run.
    steers: Mutex<HashMap<String, Vec<WrittenSteer>>>,
    steer: Mutex<Option<Arc<dyn crate::control::SteerChannel>>>,
    slots: Option<Arc<tokio::sync::Semaphore>>,
    on_settled: Mutex<Option<SettledCallback>>,
    on_settled_ack: Mutex<Option<SettledAckCallback>>,
    on_stalled: Mutex<Option<StalledCallback>>,
    /// Record listeners by key (a key set again replaces its listener).
    listeners: Mutex<HashMap<String, RecordListener>>,
    /// `Some(sequence)` while the owning session is held (task-integration.md §6).
    hold: tokio::sync::watch::Sender<Option<u64>>,
    /// The delivery batcher of this manager, once a session sender is bound.
    batcher: Mutex<Option<Arc<SettledBatcher>>>,
    /// Notices to the parent sent while it was held, in order (task-integration.md §6); they go
    /// out when the hold ends. Locked across hold checks so none overtakes an earlier one.
    held_notices: Mutex<Vec<HeldNotice>>,
    /// Agents whose settled tasks are not continued (`resumable: false`).
    single_run_agents: Mutex<Vec<String>>,
    /// Tool calls about to return a task's result themselves, by id.
    readers: Mutex<HashMap<String, Readers>>,
    /// Results a tool call returned that the session has not recorded yet
    /// ([`TaskManager::settle_returned`]).
    returning: Mutex<Vec<Returned>>,
    /// Tasks whose result the host refused to take, by id ([`TaskManager::resend_refused`]).
    refused: Mutex<BTreeSet<String>>,
    /// The permission mode of each session that starts tasks here, by session id; a run takes
    /// its owner's mode when it starts.
    permissions: Mutex<HashMap<String, PermissionSource>>,
    /// Where each session that starts tasks here reads its `task.allowedProviders`, by session id;
    /// a launch is held to what its owner reads then, and a session with no source to the list this
    /// manager started with.
    allowed_providers: Mutex<HashMap<String, AllowedProvidersSource>>,
    /// Where each session that starts tasks here reads its available models, by session id; a
    /// child under `task.allowedProviders` is scoped to the listed ones (omo #16712).
    available_models: Mutex<HashMap<String, AvailableModelsSource>>,
}

/// The result of one run, on its way to the parent as the result of tool call `call`.
struct Returned {
    id: String,
    run: u32,
    call: ResultCall,
}

/// A tool call whose result the session records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResultCall {
    pub session: String,
    pub id: String,
}

/// The [`Reader`]s of one task's result.
#[derive(Default)]
struct Readers {
    calls: usize,
    /// The run settled and sent no message, so it is up to these calls that the parent gets the
    /// result.
    left_to_them: bool,
}

/// A tool call that returns a task's result itself (a foreground `task` or `task_resume`,
/// `task_output` with `wait`). The result counts as delivered only through [`Reader::returned`]. A
/// reader dropped without it (its call was aborted, failed or stopped waiting) gives the result to
/// the background delivery, so the parent gets it as a message.
pub(crate) struct Reader<'a> {
    manager: &'a TaskManager,
    id: String,
}

impl Reader<'_> {
    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    /// The call returns the settled result now. It counts as delivered once the session recorded the
    /// result of tool call `call` ([`TaskManager::settle_returned`]), because an abort can still
    /// drop it; with no `call` the caller has it already.
    pub(crate) fn returned(self, call: Option<&ResultCall>) {
        let run = self.manager.options.state.load(&self.id);
        match (call, run) {
            (Some(call), Some(record)) => lock(&self.manager.returning).push(Returned {
                id: self.id.clone(),
                run: record.runs,
                call: call.clone(),
            }),
            _ => self.manager.mark_delivered(std::slice::from_ref(&self.id)),
        }
    }
}

impl Drop for Reader<'_> {
    fn drop(&mut self) {
        let returning = lock(&self.manager.returning)
            .iter()
            .any(|returned| returned.id == self.id);
        // The record is written before the reader unregisters: a run that settles and finds no
        // reader goes by the record (`TaskManager::left_to_readers`).
        if !returning {
            self.manager.move_to_background(&self.id);
        }
        let left_to_them = {
            let mut readers = lock(&self.manager.readers);
            let Some(entry) = readers.get_mut(&self.id) else {
                return;
            };
            entry.calls -= 1;
            if entry.calls > 0 {
                return;
            }
            let left_to_them = entry.left_to_them;
            readers.remove(&self.id);
            left_to_them
        };
        if left_to_them
            && !returning
            && let Some(record) = self.manager.options.state.load(&self.id)
            && record.awaits_delivery()
        {
            self.manager.deliver_found(std::slice::from_ref(&record));
        }
    }
}

/// A listener key no other owner uses, for listeners added and removed by the same owner
/// ([`TaskManager::set_change_listener`]).
#[must_use]
pub fn unique_listener_key(prefix: &str) -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{prefix}:{id}")
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The child's user message: the shared context (when any) and the task.
pub fn compose_prompt(context: Option<&str>, task: &str) -> String {
    match context.map(str::trim).filter(|c| !c.is_empty()) {
        Some(context) => format!("# Context\n{context}\n\n# Task\n{}", task.trim()),
        None => task.trim().to_owned(),
    }
}

/// The changed files of the repository at `cwd`, one `XY path` entry each.
async fn git_status(cwd: &Path) -> Option<BTreeSet<String>> {
    let mut command = tokio::process::Command::new("git");
    maho_support::clear_repository_env(command.as_std_mut());
    let output = command
        .args(["status", "--porcelain", "-z", "--untracked-files=all"])
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .ok()?;
    output
        .status
        .success()
        .then(|| status_entries(&String::from_utf8_lossy(&output.stdout)))
}

/// The entries of `git status --porcelain -z`. Its paths are never quoted; a rename or copy is
/// followed by its old path, which is dropped.
fn status_entries(output: &str) -> BTreeSet<String> {
    let mut fields = output.split_terminator('\0');
    let mut entries = BTreeSet::new();
    while let Some(entry) = fields.next() {
        if entry
            .bytes()
            .take(2)
            .any(|code| matches!(code, b'R' | b'C'))
        {
            fields.next();
        }
        entries.insert(entry.to_owned());
    }
    entries
}

fn changed_files(before: &BTreeSet<String>, after: &BTreeSet<String>) -> Vec<String> {
    after
        .difference(before)
        .filter_map(|entry| entry.get(3..))
        .map(str::to_owned)
        .collect()
}

impl TaskManager {
    pub fn new(options: TaskManagerOptions) -> Arc<Self> {
        let slots = (options.settings.concurrency > 0)
            .then(|| Arc::new(tokio::sync::Semaphore::new(options.settings.concurrency)));
        let ids = IdAllocator::seeded_from(&options.state.root);
        Arc::new(Self {
            options,
            ids: Mutex::new(ids),
            live: Mutex::default(),
            io: Mutex::default(),
            busy: Mutex::default(),
            cancelling: Mutex::default(),
            steers: Mutex::default(),
            steer: Mutex::default(),
            slots,
            on_settled: Mutex::default(),
            on_settled_ack: Mutex::default(),
            on_stalled: Mutex::default(),
            listeners: Mutex::default(),
            hold: tokio::sync::watch::channel(None).0,
            batcher: Mutex::default(),
            held_notices: Mutex::default(),
            single_run_agents: Mutex::default(),
            readers: Mutex::default(),
            returning: Mutex::default(),
            refused: Mutex::default(),
            permissions: Mutex::default(),
            allowed_providers: Mutex::default(),
            available_models: Mutex::default(),
        })
    }

    /// Sets where `session`'s permission mode is read for the tasks it owns.
    pub fn set_permission_source(&self, session: &str, source: PermissionSource) {
        lock(&self.permissions).insert(session.to_owned(), source);
    }

    /// The permission mode a run of a task owned by `owner` inherits.
    fn child_permissions(&self, owner: Option<&str>) -> ChildPermissions {
        let source = owner.and_then(|owner| lock(&self.permissions).get(owner).cloned());
        source.map(|read| read()).unwrap_or_default()
    }

    /// Sets where `session`'s `task.allowedProviders` is read when a task it owns is launched or
    /// resumed, so a list a reload narrowed holds the next launch at once.
    pub fn set_allowed_providers_source(&self, session: &str, source: AllowedProvidersSource) {
        lock(&self.allowed_providers).insert(session.to_owned(), source);
    }

    /// Sets where `session`'s available models are read when a task it owns is launched, resumed
    /// or run, to scope the child under `task.allowedProviders` (omo #16712).
    pub fn set_available_models_source(&self, session: &str, source: AvailableModelsSource) {
        lock(&self.available_models).insert(session.to_owned(), source);
    }

    /// Sets the agents whose settled tasks [`TaskManager::resume`] refuses to continue.
    pub fn set_single_run_agents(&self, agents: Vec<String>) {
        *lock(&self.single_run_agents) = agents;
    }

    /// Sets (or with `None` removes) the record listener stored under `key` (see
    /// [`RecordListener`]). Owners that add and remove their own listener use
    /// [`unique_listener_key`].
    pub fn set_change_listener(&self, key: &str, listener: Option<RecordListener>) {
        let mut listeners = lock(&self.listeners);
        match listener {
            Some(listener) => {
                listeners.insert(key.to_owned(), listener);
            }
            None => {
                listeners.remove(key);
            }
        }
    }

    /// Tells the listeners about a written record (called with no manager lock held).
    fn changed(&self, record: &TaskRecord) {
        let listeners: Vec<RecordListener> = lock(&self.listeners).values().cloned().collect();
        for listener in listeners {
            listener(record);
        }
    }

    /// Sets the channel that steers running children (`None` = sends to a running task are
    /// queued as a follow-up run).
    pub fn set_steer_channel(&self, channel: Option<Arc<dyn crate::control::SteerChannel>>) {
        *lock(&self.steer) = channel;
    }

    pub(crate) fn steer_channel(&self) -> Option<Arc<dyn crate::control::SteerChannel>> {
        lock(&self.steer).clone()
    }

    pub(crate) fn busy(&self) -> &Mutex<std::collections::HashSet<String>> {
        &self.busy
    }

    pub(crate) fn cancelling(&self) -> &Mutex<HashMap<String, Option<String>>> {
        &self.cancelling
    }

    pub(crate) fn steers(&self) -> &Mutex<HashMap<String, Vec<WrittenSteer>>> {
        &self.steers
    }

    pub(crate) fn live_here(&self, id: &str) -> bool {
        self.is_live(id)
    }

    /// Stops the run of `id` when it is live here; `None` when it is not. The child of a re-attached
    /// run is told to end by `end`, and the run counts as cancelled only after that worked.
    ///
    /// # Errors
    /// The child was not told to end: the run goes on, and a later cancel tries again.
    pub(crate) fn stop_live(
        &self,
        id: &str,
        end: impl FnOnce(u32) -> std::io::Result<()>,
    ) -> Option<Result<(), String>> {
        let (cancel, followed) = {
            let live = lock(&self.live);
            let live = live.get(id)?;
            (live.cancel.clone(), live.followed.clone())
        };
        let Some(followed) = followed else {
            cancel.cancel();
            return Some(Ok(()));
        };
        let _ending = lock(&followed.ending);
        // A child that ended by itself is settled from its transcript.
        Some(end_child(&followed.record, end).map(|ended| {
            if ended {
                cancel.cancel();
            }
        }))
    }

    /// Loads, changes and saves the record of `id` under the record lock.
    ///
    /// # Errors
    /// Unknown id or a write error.
    pub(crate) fn update<T>(
        &self,
        id: &str,
        change: impl FnOnce(&mut TaskRecord) -> T,
    ) -> Result<(TaskRecord, T), String> {
        let (record, value) = {
            let _io = lock(&self.io);
            let Some(mut record) = self.options.state.load(id) else {
                return Err(unknown_task(id));
            };
            let value = change(&mut record);
            self.options
                .state
                .save(&record)
                .map_err(|error| format!("cannot save the task record: {error}"))?;
            (record, value)
        };
        self.changed(&record);
        Ok((record, value))
    }

    pub fn state(&self) -> &StateDir {
        &self.options.state
    }

    pub fn settings(&self) -> &TaskSettings {
        &self.options.settings
    }

    /// `task.allowedProviders` at launch (omo #16403): a child whose `model` is unlisted, names no
    /// provider or is unset cannot be proven to stay on the list, so it is refused. The list is the
    /// one the `owner` session reads now, else the one this manager started with. A list that
    /// matches none of the owner's available models is refused too (omo #16712): the child's scope
    /// would be empty, which means every model. So is an owner that has no source of available
    /// models, which is no fault of the list.
    fn refuse_unlisted_model(
        &self,
        owner: Option<&str>,
        model: Option<&str>,
    ) -> Result<(), String> {
        let Some(allowed) = self.allowed_providers_for(owner) else {
            return Ok(());
        };
        let model = model.unwrap_or_default();
        if !is_provider_allowed(model, Some(allowed.as_slice())) {
            return Err(allowed_providers_refusal(model, &allowed));
        }
        self.scope_under(owner, &allowed).map(|_| ())
    }

    /// The `task.allowedProviders` the `owner` session reads now, else the one this manager started
    /// with (`None` = every provider).
    fn allowed_providers_for(&self, owner: Option<&str>) -> Option<Vec<String>> {
        let source = owner.and_then(|owner| lock(&self.allowed_providers).get(owner).cloned());
        match source {
            Some(read) => read(),
            None => self.options.settings.allowed_providers.clone(),
        }
    }

    /// The `owner` session's available models, read now; `None` when no source reports them for it.
    fn available_models_for(&self, owner: Option<&str>) -> Option<Vec<String>> {
        let source = owner.and_then(|owner| lock(&self.available_models).get(owner).cloned())?;
        Some(source())
    }

    /// The model scope a run of a task owned by `owner` starts with (omo #16712). The models are
    /// read only under a list: without one the child keeps its own scope.
    fn child_scope(&self, owner: Option<&str>) -> Result<Option<Vec<String>>, String> {
        match self.allowed_providers_for(owner) {
            Some(allowed) => self.scope_under(owner, &allowed),
            None => Ok(None),
        }
    }

    /// The scope of a child of `owner` under the list `allowed`: the listed models among those
    /// `owner` can use now. Refused when the list matches none, and when `owner` has no source of
    /// available models (no scope can be computed, which is not the list's doing).
    fn scope_under(
        &self,
        owner: Option<&str>,
        allowed: &[String],
    ) -> Result<Option<Vec<String>>, String> {
        let Some(available) = self.available_models_for(owner) else {
            return Err(ChildModelScopeUnknownError {
                allowed_providers: allowed.to_vec(),
            }
            .to_string());
        };
        child_model_scope(&available, Some(allowed)).map_err(|error| error.to_string())
    }

    /// Sets the delivery callback for background results.
    pub fn set_on_settled(&self, callback: Option<SettledCallback>) {
        *lock(&self.on_settled) = callback;
    }

    /// Sets the delivery callback whose returned ack is awaited before waiters wake.
    pub fn set_on_settled_ack(&self, callback: Option<SettledAckCallback>) {
        *lock(&self.on_settled_ack) = callback;
    }

    /// Sets how the parent is told about a silent background task (`task.stall_notice_ms`).
    pub(crate) fn set_on_stalled(&self, callback: StalledCallback) {
        *lock(&self.on_stalled) = Some(callback);
    }

    /// Tells the parent about the silence `stall` of the running task `id`, once it is due. A held
    /// session is told after the release, if the child is still silent then.
    fn report_stall(&self, id: &str, stall: &StallWatch) {
        if !stall.due() || self.is_held() {
            return;
        }
        let Some(callback) = lock(&self.on_stalled).clone() else {
            return;
        };
        // The stored record: a foreground run may have been promoted since it started.
        let stored = self.options.state.load(id);
        if let Some(record) = stored.filter(|record| record.background) {
            stall.sent(&callback(&record, &stall.notice(&record)));
        }
    }

    /// The delivery batcher of this manager (created on first use).
    pub(crate) fn settled_batcher(&self) -> Arc<SettledBatcher> {
        Arc::clone(
            lock(&self.batcher)
                .get_or_insert_with(|| Arc::new(SettledBatcher::new(self.hold.subscribe()))),
        )
    }

    /// Detaches a shutting-down session's callbacks, sources, and listeners from this manager.
    /// Returns `true` when the manager has no live tasks or pending deliveries and can be evicted
    /// from the global `MANAGERS` table.
    pub(crate) fn unbind_session(
        &self,
        session_id: &str,
        spend_listener_key: &str,
        updated_listener_key: &str,
    ) -> bool {
        lock(&self.permissions).remove(session_id);
        lock(&self.allowed_providers).remove(session_id);
        lock(&self.available_models).remove(session_id);
        {
            let mut listeners = lock(&self.listeners);
            listeners.remove(spend_listener_key);
            listeners.remove(updated_listener_key);
        }
        *lock(&self.on_stalled) = None;
        *lock(&self.steer) = None;
        if let Some(batcher) = lock(&self.batcher).as_ref() {
            batcher.clear_outlet();
        }
        let idle = lock(&self.live).is_empty()
            && lock(&self.held_notices).is_empty()
            && lock(&self.returning).is_empty()
            && lock(&self.refused).is_empty()
            && lock(&self.busy).is_empty();
        if idle {
            *lock(&self.on_settled) = None;
            *lock(&self.on_settled_ack) = None;
            *lock(&self.batcher) = None;
            lock(&self.listeners).clear();
        }
        idle
    }

    /// Holds the owning session at pause `sequence` (task-integration.md §6): queued runs do not
    /// start and settled results stay queued until [`TaskManager::release`]. Running children keep
    /// running.
    pub fn hold(&self, sequence: u64) {
        self.hold.send_modify(|held| {
            *held = Some(held.map_or(sequence, |current| current.max(sequence)));
        });
        self.announce_active();
    }

    /// Ends the hold when `sequence` is not older than it; returns whether it ended. Queued runs
    /// start and the results kept during the hold go out together.
    pub fn release(&self, sequence: u64) -> bool {
        // Taken first, so a notice sent while this release runs waits behind the held ones.
        let mut held_notices = lock(&self.held_notices);
        let released = self.hold.send_if_modified(|held| match *held {
            Some(current) if sequence >= current => {
                *held = None;
                true
            }
            _ => false,
        });
        if released {
            for send in held_notices.drain(..) {
                if let Err(error) = send() {
                    maho_ext_api::diagnostic(&format!(
                        "task: a notice kept during the hold was not delivered: {error}"
                    ));
                }
            }
            drop(held_notices);
            self.announce_active();
        }
        released
    }

    /// Runs `send` (a notice to the parent) now and returns its result, or, when the owning
    /// session is held, keeps it until the hold ends and returns `Ok` (task-integration.md §6: no
    /// progress the user did not ask for). Notices keep their order either way.
    ///
    /// # Errors
    /// The error of a notice sent now.
    pub fn send_unless_held(&self, send: HeldNotice) -> Result<(), String> {
        let mut held_notices = lock(&self.held_notices);
        if self.is_held() {
            held_notices.push(send);
            Ok(())
        } else {
            send()
        }
    }

    /// Tells the listeners about each active record: a hold change moves them between running or
    /// queued and paused (task-integration.md §1.3) without any record write.
    fn announce_active(&self) {
        for record in self.options.state.load_all() {
            if record.status.is_active() {
                self.changed(&record);
            }
        }
    }

    /// Whether the owning session is held.
    pub fn is_held(&self) -> bool {
        self.hold.borrow().is_some()
    }

    /// Records that the parent durably recorded the results of the settled tasks `ids`.
    pub(crate) fn mark_delivered(&self, ids: &[String]) {
        let at = now_ms();
        for id in ids {
            let _ = self.update(id, |record| {
                // A run that already started again reports its own result later.
                if !record.status.is_active() && !delivered(record) {
                    record.delivered_at_ms = Some(at);
                }
            });
        }
    }

    /// Marks the results returned to `session` whose tool call `recorded` finds in it as delivered.
    /// With `run_ended` no other call can still be recorded, so the parent gets the rest as a message.
    pub(crate) fn settle_returned(
        &self,
        session: &str,
        run_ended: bool,
        recorded: impl FnOnce(&[&str]) -> BTreeSet<String>,
    ) {
        let returned: Vec<Returned> = lock(&self.returning)
            .extract_if(.., |one| one.call.session == session)
            .collect();
        if returned.is_empty() {
            return;
        }
        let calls: Vec<&str> = returned.iter().map(|one| one.call.id.as_str()).collect();
        let recorded = recorded(&calls);
        for one in returned {
            // A later run reports its own result.
            let current = self
                .options
                .state
                .load(&one.id)
                .is_some_and(|record| record.runs == one.run && !record.status.is_active());
            if !current {
                continue;
            }
            if recorded.contains(&one.call.id) {
                self.mark_delivered(std::slice::from_ref(&one.id));
            } else if run_ended {
                self.move_to_background(&one.id);
                if let Some(record) = self.options.state.load(&one.id)
                    && record.awaits_delivery()
                {
                    self.deliver_found(std::slice::from_ref(&record));
                }
            } else {
                lock(&self.returning).push(one);
            }
        }
    }

    /// Records that the host refused the message with the results of `ids`.
    pub(crate) fn refused(&self, ids: impl IntoIterator<Item = String>) {
        lock(&self.refused).extend(ids);
    }

    /// Sends the refused results again, once the parent is idle. An unmarked result that was not
    /// refused is still on its way: sending it too would show it to the parent twice.
    pub(crate) fn resend_refused(&self) {
        let refused = std::mem::take(&mut *lock(&self.refused));
        let records: Vec<TaskRecord> = refused
            .iter()
            .filter_map(|id| self.options.state.load(id))
            .filter(TaskRecord::awaits_delivery)
            .collect();
        self.deliver_found(&records);
    }

    /// Registers a tool call that returns the result of `id` itself.
    pub(crate) fn reader(&self, id: &str) -> Reader<'_> {
        lock(&self.readers).entry(id.to_owned()).or_default().calls += 1;
        Reader {
            manager: self,
            id: id.to_owned(),
        }
    }

    /// Turns a foreground run whose tool call ended into a background one, running or settled,
    /// unless the call returned its result.
    fn move_to_background(&self, id: &str) {
        let owed = |record: &TaskRecord| !record.background && !record.quiet && !delivered(record);
        // Most calls returned their result or read a background run: nothing to write then.
        if self.options.state.load(id).as_ref().is_some_and(owed) {
            let _ = self.update(id, |record| {
                if owed(record) {
                    record.background = true;
                    record.delivered_at_ms = None;
                }
            });
        }
    }

    /// Moves the active foreground task `id` to the background (task-integration.md §8): its
    /// result is then delivered as a message when it settles. Returns `false` when it already
    /// settled (its result is read inline).
    pub fn promote(&self, id: &str) -> bool {
        self.update(id, |record| {
            let active = record.status.is_active();
            if active {
                record.background = true;
            }
            active
        })
        .is_ok_and(|(_, active)| active)
    }

    /// Picks up what an ended process of `session` left in this state directory
    /// (task-integration.md §5): children still running are re-attached (when
    /// `task.resume_children` allows it) and delivered when they exit; runs whose child is gone are
    /// settled from the child's transcript; every settled result the parent never got (a background
    /// one it did not record, a foreground one whose tool call ended with the process) is delivered,
    /// all in one batch. Returns the ids handed to delivery now.
    pub fn recover(self: &Arc<Self>, session: &str) -> Vec<String> {
        let resume_children = self.options.settings.resume_children;
        let sessions = self.options.state.sessions_dir();
        let mut found = Vec::new();
        // The calls of an earlier start are over; their results go by the records.
        lock(&self.returning).retain(|one| one.call.session != session);
        for record in self.options.state.load_all() {
            // A result a tool call is about to return is not left behind.
            let read = lock(&self.readers)
                .get(&record.id)
                .is_some_and(|entry| entry.calls > 0);
            if record.owner_session.as_deref() != Some(session) || read || self.is_live(&record.id)
            {
                continue;
            }
            let record = if record.status.is_active() {
                let alive = record.status == TaskStatus::Running && is_task_child(&record);
                if alive && resume_children {
                    self.reattach(record);
                    continue;
                }
                let settled = self.update(&record.id, |stored| {
                    // The tool call that waited on a foreground run ended with its process: the
                    // result can only come back as a message now.
                    stored.background = true;
                    if alive {
                        stored.status = TaskStatus::Interrupted;
                        stored.finished_at_ms.get_or_insert_with(now_ms);
                    } else {
                        settle_orphan(stored, &sessions);
                    }
                });
                match settled {
                    Ok((settled, ())) => settled,
                    Err(_) => continue,
                }
            } else if record.delivered_at_ms == Some(OWED_BY_CALL) {
                // It settled, and its tool call ended with its process before returning the result.
                self.move_to_background(&record.id);
                match self.options.state.load(&record.id) {
                    Some(stored) => stored,
                    None => continue,
                }
            } else {
                record
            };
            if record.awaits_delivery() {
                found.push(record);
            }
        }
        self.deliver_found(&found);
        found.into_iter().map(|record| record.id).collect()
    }

    /// Hands `records` to delivery as one batch (or to the plain callback when no batcher is
    /// bound).
    fn deliver_found(&self, records: &[TaskRecord]) {
        if records.is_empty() {
            return;
        }
        lock(&self.refused).retain(|id| records.iter().all(|record| record.id != *id));
        let batcher = lock(&self.batcher).clone();
        if let Some(batcher) = batcher {
            // Nobody waits on these results: the acks are not needed.
            drop(batcher.submit_records(records));
            return;
        }
        let callback = lock(&self.on_settled).clone();
        if let Some(callback) = callback {
            for record in records {
                callback(record, &self.envelope(record));
            }
        }
    }

    /// Follows the running child of `record`, started by an ended process, until it exits; then
    /// settles it from its transcript and delivers its result. While followed it is live here, so
    /// waits, cancels and counts treat it like a run started by this process.
    fn reattach(self: &Arc<Self>, mut record: TaskRecord) {
        let cancel = CancelToken::default();
        let (done_tx, done_rx) = tokio::sync::watch::channel(false);
        let generation = GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let followed = Arc::new(Followed {
            record: record.clone(),
            ending: Mutex::default(),
        });
        lock(&self.live).insert(
            record.id.clone(),
            Live {
                cancel: cancel.clone(),
                followed: Some(Arc::clone(&followed)),
                done: done_rx,
                generation,
            },
        );
        // The tool call that waited on a foreground run ended with its process: from now on the
        // result comes back as a message, and the run counts as background work while it runs
        // (task-integration.md §5.1.3).
        if !record.background
            && let Ok((stored, ())) = self.update(&record.id, |stored| stored.background = true)
        {
            record = stored;
        }
        let manager = Arc::clone(self);
        tokio::spawn(async move {
            let id = record.id.clone();
            let mut usage = UsageTracker::start(
                &manager.options.state.sessions_dir(),
                &record.session_id,
                0.0,
            );
            let mut stall = StallWatch::new(manager.options.settings.stall_notice);
            let mut check = tokio::time::interval(REATTACH_CHECK);
            while child_alive(&record).await {
                if usage.poll() {
                    stall.active();
                } else {
                    manager.report_stall(&id, &stall);
                }
                check.tick().await;
            }
            // Off the runtime threads: a cancel under way holds the lock until its kill is done.
            let stopping = tokio::task::spawn_blocking(move || {
                let _ending = lock(&followed.ending);
                cancel.is_cancelled()
            })
            .await
            .unwrap_or(false);
            let reason = lock(&manager.cancelling).get(&id).cloned().flatten();
            let sessions = manager.options.state.sessions_dir();
            let mut settled = manager.update(&id, |stored| {
                stored.background = true;
                if stopping {
                    stored.status = TaskStatus::Cancelled;
                    stored.pending_messages.clear();
                    stored.finished_at_ms = Some(now_ms());
                    if reason.is_some() {
                        stored.error.clone_from(&reason);
                    }
                } else {
                    settle_orphan(stored, &sessions);
                }
            });
            if let Ok((settled, ())) = &mut settled {
                manager.report(settled).await;
            }
            lock(&manager.cancelling).remove(&id);
            {
                let mut live = lock(&manager.live);
                if live
                    .get(&id)
                    .is_some_and(|entry| entry.generation == generation)
                {
                    live.remove(&id);
                }
            }
            // As in `launch`: the run is over only once it left `live`, so wake sources drain
            // here, after the delivery was handed over (task-integration.md §3.3).
            if let Ok((settled, ())) = &settled {
                manager.changed(settled);
            }
            let _ = done_tx.send(true);
        });
    }

    fn is_live(&self, id: &str) -> bool {
        lock(&self.live).contains_key(id)
    }

    /// The record of `id`, reconciled against live processes.
    pub fn get(&self, id: &str) -> Option<TaskRecord> {
        // A task saves its final record before leaving `live`: checking before the load keeps a
        // concurrently finishing task from being overwritten as interrupted.
        let live_before = self.is_live(id);
        let record = self.options.state.load(id)?;
        Some(self.reconciled(record, live_before))
    }

    /// `record` as loaded, or marked interrupted when nothing runs it. A start saves its record
    /// before it is in `live`, both under the record lock, so what looks orphaned is judged again
    /// under that lock.
    fn reconciled(&self, record: TaskRecord, live_before: bool) -> TaskRecord {
        let id = record.id.clone();
        if !reconcile(&mut record.clone(), live_before || self.is_live(&id)) {
            return record;
        }
        let stored = {
            let _io = lock(&self.io);
            let Some(mut stored) = self.options.state.load(&id) else {
                return record;
            };
            if !reconcile(&mut stored, self.is_live(&id)) {
                return stored;
            }
            let _ = self.options.state.save(&stored);
            stored
        };
        self.changed(&stored);
        stored
    }

    /// Every task of this state directory, oldest first.
    pub fn list(&self) -> Vec<TaskRecord> {
        let live: std::collections::HashSet<String> = lock(&self.live).keys().cloned().collect();
        self.options
            .state
            .load_all()
            .into_iter()
            .map(|record| {
                let live_before = live.contains(&record.id);
                self.reconciled(record, live_before)
            })
            .collect()
    }

    /// The `<task-result>` envelope of `id` (current state).
    pub fn result_text(&self, id: &str) -> Option<String> {
        let record = self.get(id)?;
        Some(self.envelope(&record))
    }

    fn envelope(&self, record: &TaskRecord) -> String {
        let state = &self.options.state;
        format_result(
            record,
            &state.read_output(&record.id),
            &state.read_log_tail(&record.id, 4_000),
            &state.output_path(&record.id).to_string_lossy(),
        )
    }

    /// Starts a task; returns its record (queued or running). The run continues on the tokio
    /// runtime.
    ///
    /// # Errors
    /// Isolation requested without a backend, or the state directory cannot be written.
    pub fn start(self: &Arc<Self>, request: SpawnRequest) -> Result<TaskRecord, String> {
        self.refuse_unlisted_model(
            request.owner_session.as_deref(),
            request.choice.model.as_deref(),
        )?;
        if request.isolated && self.options.isolation.is_none() {
            return Err(
                "isolated tasks need a workspace isolation backend, which this build does not provide"
                    .to_owned(),
            );
        }
        let base = request
            .name
            .clone()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| name_from_task(&request.task));
        let state = &self.options.state;
        std::fs::create_dir_all(&state.root)
            .map_err(|error| format!("cannot create {}: {error}", state.root.display()))?;
        let id = loop {
            let candidate = lock(&self.ids).allocate(&base);
            match std::fs::File::create_new(state.record_path(&candidate)) {
                Ok(_) => break candidate,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(format!("cannot reserve task id {candidate}: {error}")),
            }
        };
        let mut system = request
            .agent
            .system_prompt
            .replace(crate::agents::DATE_PLACEHOLDER, &crate::agents::today());
        if let Some(append) = request.choice.prompt_append.as_deref() {
            system.push_str("\n\n");
            system.push_str(append);
        }
        if request.options.tools.is_none() && request.agent.researches_as_agy(&request.choice) {
            system.push_str("\n\n");
            system.push_str(maho_ai::agy_tool_wire::READ_ONLY_SHELL_RULE);
        }
        if !system.trim().is_empty() {
            std::fs::write(state.prompt_path(&id), system.trim())
                .map_err(|error| format!("cannot write the task prompt: {error}"))?;
        }
        let mut exclude = request.agent.disallowed_tools.clone();
        for tool in &request.choice.disabled_tools {
            if !exclude.contains(tool) {
                exclude.push(tool.clone());
            }
        }
        let record = TaskRecord {
            id: id.clone(),
            agent: request.agent.name.clone(),
            description: describe(&request.options, &request.task),
            status: TaskStatus::Queued,
            model: request.choice.model.clone(),
            thinking: request.choice.thinking.clone(),
            model_source: request.choice.source.clone(),
            session_id: request
                .options
                .session_id
                .clone()
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            cwd: request.cwd.clone(),
            background: request.background,
            pid: None,
            exit_code: None,
            error: None,
            runs: 1,
            started_at_ms: now_ms(),
            finished_at_ms: None,
            changed_files: Vec::new(),
            hook_notes: Vec::new(),
            tools: request
                .options
                .tools
                .clone()
                .or_else(|| request.agent.tools_for(&request.choice)),
            exclude_tools: exclude,
            env: request.options.env.clone(),
            isolated: request.isolated,
            group: request.group.clone(),
            pane: request.pane,
            quiet: request.quiet,
            name: request.name.clone().filter(|name| !name.trim().is_empty()),
            owner_session: request.owner_session.clone(),
            root_session: request.root_session.clone(),
            pending_messages: Vec::new(),
            dropped_providers: Vec::new(),
            dropped_models: Vec::new(),
            model_refusals: Vec::new(),
            failure_kind: None,
            pid_started_at_ms: None,
            pid_start: None,
            owner_kind: request.owner_kind,
            cost_usd: None,
            turns: None,
            tool_calls: None,
            input_tokens: None,
            output_tokens: None,
            cache_read_tokens: None,
            activity: None,
            delivered_at_ms: None,
            task_summary: clipped(request.options.task_summary.as_deref(), SUMMARY_CHARS),
            isolation_apply: request.options.isolation.apply,
            isolation_merge: request.options.isolation.merge.clone(),
        };
        let prompt = format!(
            "{}{}",
            request.options.skill_prefix,
            compose_prompt(request.context.as_deref(), &request.task)
        );
        {
            let _io = lock(&self.io);
            state
                .save(&record)
                .map_err(|error| format!("cannot save the task record: {error}"))?;
            self.launch(record.clone(), prompt, request.choice.fallback.clone());
        }
        self.changed(&record);
        Ok(record)
    }

    /// Sets the model a settled task's next run uses.
    ///
    /// # Errors
    /// Unknown id, the task is still active, or the model is not allowed.
    pub fn set_model(&self, id: &str, model: &str) -> Result<(), String> {
        let _io = lock(&self.io);
        let Some(mut record) = self.options.state.load(id) else {
            return Err(unknown_task(id));
        };
        reconcile(&mut record, self.is_live(id));
        if record.status.is_active() {
            return Err(format!(
                "Task \"{id}\" is still {}; wait for it or cancel it first",
                record.status.as_str()
            ));
        }
        self.refuse_unlisted_model(record.owner_session.as_deref(), Some(model))?;
        record.model = Some(model.to_owned());
        record.model_source = "explicit".to_owned();
        self.options
            .state
            .save(&record)
            .map_err(|error| format!("cannot save the task record: {error}"))
    }

    /// Runs a finished task again in its own session with a follow-up `prompt`.
    ///
    /// # Errors
    /// Unknown id, the task is still active, or its agent's tasks are not continued.
    pub fn resume(
        self: &Arc<Self>,
        id: &str,
        prompt: Option<&str>,
        background: bool,
    ) -> Result<TaskRecord, String> {
        let _io = lock(&self.io);
        let Some(mut record) = self.options.state.load(id) else {
            return Err(unknown_task(id));
        };
        reconcile(&mut record, self.is_live(id));
        if record.status.is_active() {
            return Err(format!(
                "Task \"{id}\" is still {}; wait for it or cancel it first",
                record.status.as_str()
            ));
        }
        if record.isolated && self.options.isolation.is_none() {
            return Err(format!(
                "Task \"{id}\" ran isolated and cannot be resumed here"
            ));
        }
        if lock(&self.single_run_agents).contains(&record.agent) {
            return Err(format!(
                "Task \"{id}\" ran agent {} whose tasks are not continued; start a fresh task instead",
                record.agent
            ));
        }
        // A record kept from before the allowlist narrowed is held to it like a new task.
        self.refuse_unlisted_model(record.owner_session.as_deref(), record.model.as_deref())?;
        let prompt = prompt
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .unwrap_or(DEFAULT_RESUME_PROMPT)
            .to_owned();
        // Messages left over from an earlier parent process run first, then the new prompt; steers
        // the child's transcript already holds are not sent again (task.md Delta D7).
        let transcript = self.transcript(&record);
        drop_admitted(&mut record.pending_messages, transcript.as_ref());
        let mut texts: Vec<String> = std::mem::take(&mut record.pending_messages)
            .into_iter()
            .map(|message| message.text)
            .collect();
        texts.push(prompt);
        prepare_next_run(&mut record, background);
        self.options
            .state
            .save(&record)
            .map_err(|error| format!("cannot save the task record: {error}"))?;
        self.launch(record.clone(), texts.join("\n\n"), None);
        self.changed(&record);
        Ok(record)
    }

    /// The text of `record`'s current run, one entry per line: the child's session (latest run),
    /// else the final answer once settled, else the tail of the stderr log.
    pub fn run_transcript(&self, record: &TaskRecord) -> Vec<String> {
        let state = &self.options.state;
        let session = crate::steering::session_file(&state.sessions_dir(), &record.session_id)
            .and_then(|path| std::fs::read_to_string(path).ok())
            .map(|text| crate::steering::run_lines(&text))
            .filter(|lines| !lines.is_empty());
        if let Some(lines) = session {
            return lines;
        }
        let output = state.read_output(&record.id);
        let text = if !record.status.is_active() && !output.trim().is_empty() {
            output
        } else {
            state.read_log_tail(&record.id, 64 * 1024)
        };
        text.lines().map(str::to_owned).collect()
    }

    /// The child's transcript of `record`'s session (`None` = not found or unreadable).
    fn transcript(&self, record: &TaskRecord) -> Option<Transcript> {
        read_transcript(&self.options.state.sessions_dir(), &record.session_id)
    }

    /// task.md Delta D4 and omo #11355, #10832, #11343, #12182: after a failed **first** run whose
    /// text says its model was refused, moves the task to the next designated model (fresh
    /// session, same first prompt) at that model's own reasoning. A credential failure or an
    /// account-wide usage limit drops the whole provider (the parent session's model stays the last
    /// candidate of a credential failure); a model the route does not serve, a context window below
    /// the start minimum or a limit scoped to the model drops that model only and walks the
    /// designated chain alone. Returns the re-queued record and the note to keep about the failed
    /// attempt; when no designated model is left, `settled` fails as `model_chain_exhausted`.
    fn reroute(
        &self,
        settled: &mut TaskRecord,
        plan: Option<&FallbackPlan>,
    ) -> Option<(TaskRecord, String)> {
        let plan = plan?;
        if settled.status != TaskStatus::Failed
            || settled.runs != 1
            || settled.model_source.starts_with("explicit")
            || lock(&self.cancelling).contains_key(&settled.id)
            || !self
                .options
                .state
                .read_output(&settled.id)
                .trim()
                .is_empty()
        {
            return None;
        }
        let failed = settled.model.clone()?;
        let (provider, id) = split_model(&failed)?;
        let log_tail = self.options.state.read_log_tail(&settled.id, 4_000);
        let error = settled.error.as_deref().unwrap_or_default();
        let text = format!("{error}\n{log_tail}");
        let refusal = refusal_of(&text, Some(id))?;
        let entry = ModelRefusal {
            model: failed.clone(),
            reason: refusal.reason,
            detail: refusal_detail(error).or_else(|| {
                log_tail
                    .lines()
                    .rev()
                    .find(|line| !line.trim().is_empty())
                    .and_then(refusal_detail)
            }),
        };
        let mut dropped = settled.dropped_providers.clone();
        let mut dropped_models = settled.dropped_models.clone();
        let provider_wide = refusal.drops_provider(provider, &settled.model_refusals);
        if provider_wide {
            if !dropped.iter().any(|p| p == provider) {
                dropped.push(provider.to_owned());
            }
        } else if !dropped_models.contains(&failed) {
            dropped_models.push(failed.clone());
        }
        let with_parent = refusal.reason == RefusalReason::NotSignedIn;
        let Some((model, thinking)) = resolve_without(plan, &dropped, &dropped_models, with_parent)
        else {
            self.exhaust(settled, entry, &log_tail, plan.parent_model.as_deref());
            return None;
        };
        // Steers written to the refused attempt were never acted on; their pending entries ride
        // the retry's prompt, so the inbox files go and they are not reclaimed again later.
        for steer in lock(&self.steers).remove(&settled.id).unwrap_or_default() {
            let _ = std::fs::remove_file(&steer.path);
        }
        let reason = match (refusal.reason, classify(&text, Some(id))) {
            (RefusalReason::NotSignedIn, CredentialFailure::Missing) => "signed out",
            (RefusalReason::NotSignedIn, _) => "credentials rejected",
            (other, _) => other.label(),
        };
        let failure = settled
            .error
            .as_deref()
            .map(str::trim)
            .filter(|error| !error.is_empty())
            .or(entry.detail.as_deref())
            .unwrap_or(reason);
        let note = format!("Attempt on {failed} failed ({reason}); retried on {model}: {failure}");
        let base = settled
            .model_source
            .split(" (fallback")
            .next()
            .unwrap_or_default()
            .to_owned();
        let dropped_what = if provider_wide {
            provider
        } else {
            failed.as_str()
        };
        let source = format!("{base} (fallback: {dropped_what} {reason})");
        let (record, ()) = self
            .update(&settled.id, |record| {
                record.model = Some(model.clone());
                record.thinking.clone_from(&thinking);
                record.model_source = source;
                record.dropped_providers.clone_from(&dropped);
                record.dropped_models.clone_from(&dropped_models);
                record.model_refusals.push(entry);
                // The failed session holds the refused turn: the retry starts a fresh one.
                record.session_id = uuid::Uuid::new_v4().to_string();
                record.status = TaskStatus::Queued;
                record.set_child(None);
                record.exit_code = None;
                record.error = None;
                record.finished_at_ms = None;
                record.delivered_at_ms = None;
                record.changed_files.clear();
                record.hook_notes.clear();
            })
            .ok()?;
        Some((record, note))
    }

    /// Fails `settled` as [`MODEL_CHAIN_EXHAUSTED`]: its error, which the parent reads in the
    /// task result, lists every designated model that refused it and why (omo model-refusals.ts
    /// `terminalFailureFields`).
    fn exhaust(
        &self,
        settled: &mut TaskRecord,
        last: ModelRefusal,
        log_tail: &str,
        parent_model: Option<&str>,
    ) {
        let mut refusals = settled.model_refusals.clone();
        refusals.push(last);
        let description = describe_exhausted_chain(settled, &refusals, parent_model);
        let updated = self.update(&settled.id, |record| {
            let original = record
                .error
                .as_deref()
                .map(str::trim_end)
                .filter(|error| !error.is_empty())
                .map_or_else(|| tail_chars(log_tail.trim(), 1_000), str::to_owned);
            record.error = Some(if original.is_empty() {
                description
            } else {
                format!("{original}\n{description}")
            });
            record.failure_kind = Some(MODEL_CHAIN_EXHAUSTED.to_owned());
            record.model_refusals = refusals;
        });
        if let Ok((record, ())) = updated {
            *settled = record;
        }
    }

    fn launch(self: &Arc<Self>, record: TaskRecord, prompt: String, plan: Option<FallbackPlan>) {
        let cancel = CancelToken::default();
        let (done_tx, done_rx) = tokio::sync::watch::channel(false);
        let generation = GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        lock(&self.live).insert(
            record.id.clone(),
            Live {
                cancel: cancel.clone(),
                followed: None,
                done: done_rx,
                generation,
            },
        );
        let manager = Arc::clone(self);
        tokio::spawn(async move {
            let id = record.id.clone();
            let mut next = (record, prompt);
            let mut notes = Vec::new();
            let mut settled = loop {
                let (mut settled, ran) = manager
                    .execute(next.0, next.1, cancel.clone(), std::mem::take(&mut notes))
                    .await;
                if let Some((record, note)) = manager.reroute(&mut settled, plan.as_ref()) {
                    // Not a new task and not a new delivery: the same first prompt again,
                    // including the messages queued before the first run.
                    notes.push(note);
                    next = (record, ran);
                    continue;
                }
                match manager.follow_up(&mut settled) {
                    Some(follow_up) => {
                        // Each settled run of a background task is reported, also when queued
                        // messages start another run right away.
                        manager.deliver(&settled).await;
                        next = follow_up;
                    }
                    None => break settled,
                }
            };
            // Keep the task live until delivery finishes so waiters still wait on done.
            manager.report(&mut settled).await;
            lock(&manager.cancelling).remove(&id);
            {
                let mut live = lock(&manager.live);
                if live
                    .get(&id)
                    .is_some_and(|entry| entry.generation == generation)
                {
                    live.remove(&id);
                }
            }
            // The run is over only now that its delivery was handed over: wake sources drain here,
            // never before the message that wakes the parent (task-integration.md §3.3).
            manager.changed(&settled);
            let _ = done_tx.send(true);
        });
    }

    /// Reports the last run of a task as a message, unless tool calls take care of its result: the
    /// parent would see it twice.
    async fn report(&self, settled: &mut TaskRecord) {
        if settled.quiet || self.left_to_readers(settled) {
            return;
        }
        // Also a foreground run whose tool call ended while the run settled.
        settled.background = true;
        self.deliver(settled).await;
    }

    /// Whether tool calls take care of the result of the `settled` run: each one that reads it
    /// returns it or gives it to the background delivery ([`Reader`]). A foreground result always
    /// belongs to its call, also when the run settled before the call registered.
    fn left_to_readers(&self, settled: &TaskRecord) -> bool {
        let mut readers = lock(&self.readers);
        let stored = self.options.state.load(&settled.id);
        let stored = stored.as_ref().unwrap_or(settled);
        if delivered(stored) {
            return true;
        }
        if stored.background && !readers.contains_key(&settled.id) {
            return false;
        }
        readers.entry(settled.id.clone()).or_default().left_to_them = true;
        true
    }

    async fn deliver(&self, settled: &TaskRecord) {
        if settled.background && !settled.quiet {
            let callback = lock(&self.on_settled).clone();
            let ack_callback = lock(&self.on_settled_ack).clone();
            if callback.is_none() && ack_callback.is_none() {
                return;
            }
            // An earlier run's refused result is replaced by this one.
            lock(&self.refused).remove(&settled.id);
            let text = self.envelope(settled);
            if let Some(callback) = callback {
                callback(settled, &text);
            }
            if let Some(ack_callback) = ack_callback {
                // A dropped sender also ends the wait: the waiter is released either way.
                let _ = ack_callback(settled, &text).await;
            }
        }
    }

    async fn execute(
        &self,
        mut record: TaskRecord,
        prompt: String,
        cancel: CancelToken,
        mut notes: Vec<String>,
    ) -> (TaskRecord, String) {
        let state = &self.options.state;
        // A held session starts no queued run until it is released (task-integration.md §6).
        tokio::select! {
            () = released(self.hold.subscribe()) => {}
            () = cancel.cancelled() => {}
        }
        // Provider and model bounds first, then this manager's slot and the process-wide bound
        // (task-integration.md §16): a run waiting on a busy provider holds no slot or global
        // permit another provider's run could use, and every run takes them in this one order.
        let mut pools = Vec::new();
        for pool in crate::limits::pools_for(&self.options.settings, record.model.as_deref()) {
            if cancel.is_cancelled() {
                break;
            }
            tokio::select! {
                permit = pool.acquire() => pools.extend(permit),
                () = cancel.cancelled() => {}
            }
        }
        let permit = match &self.slots {
            Some(slots) if !cancel.is_cancelled() => {
                let slots = Arc::clone(slots);
                tokio::select! {
                    permit = slots.acquire_owned() => permit.ok(),
                    () = cancel.cancelled() => None,
                }
            }
            _ => None,
        };
        if let Some(global) = crate::limits::global_pool(&self.options.settings)
            && !cancel.is_cancelled()
        {
            tokio::select! {
                permit = global.acquire() => pools.extend(permit),
                () = cancel.cancelled() => {}
            }
        }
        if cancel.is_cancelled() {
            drop(permit);
            drop(pools);
            let settled = self.finish(
                record,
                &RunOutcome {
                    cancelled: true,
                    ..RunOutcome::default()
                },
                notes,
            );
            return (settled, prompt);
        }
        let mut prompt = prompt;
        {
            // The first run of a queued task carries the messages sent while it waited.
            let _io = lock(&self.io);
            if let Some(stored) = state.load(&record.id) {
                // Promoted to the background while it waited (task-integration.md §8).
                record.background |= stored.background;
                let texts: Vec<String> = stored
                    .pending_messages
                    .into_iter()
                    .map(|message| message.text)
                    .collect();
                if !texts.is_empty() {
                    prompt = format!("{prompt}\n\n{}", texts.join("\n\n"));
                }
            }
            record.pending_messages.clear();
            record.status = TaskStatus::Running;
            record.reset_run_usage();
            let _ = state.save(&record);
        }
        self.changed(&record);
        for observer in &self.options.observers {
            observer.started_in(&record, state);
        }
        // Read at every run, so a list a reload narrowed scopes a queued or resumed run too.
        let scoped_models = match self.child_scope(record.owner_session.as_deref()) {
            Ok(scope) => scope,
            Err(error) => {
                let outcome = RunOutcome {
                    error: Some(error),
                    ..RunOutcome::default()
                };
                drop(permit);
                drop(pools);
                return (self.finish(record, &outcome, notes), prompt);
            }
        };
        let mut cwd = record.cwd.clone();
        let mut workspace = None;
        if record.isolated
            && let Some(isolation) = &self.options.isolation
        {
            let overrides = IsolationOverrides::of(&record);
            match isolation
                .prepare_with(&record.id, &record.cwd, &overrides)
                .await
            {
                Ok(prepared) => {
                    cwd.clone_from(&prepared.cwd);
                    workspace = Some(prepared);
                }
                Err(error) => {
                    let outcome = RunOutcome {
                        error: Some(format!("{} isolation failed: {error}", isolation.name())),
                        ..RunOutcome::default()
                    };
                    drop(permit);
                    drop(pools);
                    return (self.finish(record, &outcome, notes), prompt);
                }
            }
        }
        let track_changes = !self.options.hooks.is_empty();
        let before = if track_changes {
            git_status(&cwd).await
        } else {
            None
        };
        let prompt_file = state.prompt_path(&record.id);
        let spec = RunSpec {
            task_id: record.id.clone(),
            session_id: record.session_id.clone(),
            cwd: cwd.clone(),
            prompt: prompt.clone(),
            system_prompt_file: prompt_file.is_file().then_some(prompt_file),
            model: record.model.clone(),
            thinking: record.thinking.clone(),
            scoped_models,
            tools: crate::agents::run_tools(record.tools.clone(), record.model.as_deref()),
            exclude_tools: record.exclude_tools.clone(),
            env: record.env.clone(),
            depth: self.options.depth + 1,
            input_path: state.input_path(&record.id),
            output_path: state.output_path(&record.id),
            log_path: state.log_path(&record.id),
            sessions_dir: state.sessions_dir(),
            root_session: record.root_session.clone(),
            parent_session: record.owner_session.clone(),
            permissions: self.child_permissions(record.owner_session.as_deref()),
        };
        let child_slot: Arc<Mutex<Option<ChildProcess>>> = Arc::default();
        let child_writer = Arc::clone(&child_slot);
        let task_id = record.id.clone();
        let mut usage = UsageTracker::start(
            &state.sessions_dir(),
            &record.session_id,
            record.cost_usd.unwrap_or(0.0),
        );
        let mut stall = StallWatch::new(self.options.settings.stall_notice);
        let run = self.options.runner.run(
            &spec,
            cancel.clone(),
            Box::new(move |pid| {
                let child = pid.map(ChildProcess::started_now);
                let _ = self.update(&task_id, |r| r.set_child(child.as_ref()));
                *lock(&child_writer) = child;
            }),
        );
        tokio::pin!(run);
        // task-integration.md §2.2: the live counters are re-read at a bounded rate. The first
        // re-read is one interval out: an interval's immediate first tick still waits for the timer
        // driver to pass the current millisecond, so runs released together would settle in
        // different ticks and leave the settled batcher's same-tick coalescing to timer luck.
        let first_refresh = tokio::time::Instant::now() + REFRESH_INTERVAL;
        let mut refresh = tokio::time::interval_at(first_refresh, REFRESH_INTERVAL);
        refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut stopping = false;
        let outcome = loop {
            tokio::select! {
                // A run that ends at once when cancelled is not reported as stopping first.
                biased;
                outcome = &mut run => break outcome,
                () = cancel.cancelled(), if !stopping => {
                    // The child gets time to stop what it started. It stays active until then, so
                    // no second run of its session can start.
                    stopping = true;
                    let _ = self.update(&record.id, |stored| {
                        stored.activity = Some(STOPPING.to_owned());
                    });
                }
                _ = refresh.tick(), if !stopping => {
                    if usage.poll() {
                        stall.active();
                        let _ = self.update(&record.id, |stored| usage.apply(stored));
                    } else {
                        self.report_stall(&record.id, &stall);
                    }
                }
            }
        };
        usage.poll();
        usage.apply(&mut record);
        record.activity = None;
        record.set_child(lock(&child_slot).as_ref());
        drop(permit);
        drop(pools);
        if let (Some(isolation), Some(workspace)) = (&self.options.isolation, &workspace) {
            match isolation.finish(workspace, outcome.succeeded()).await {
                Ok(Some(note)) => notes.push(note),
                Ok(None) => {}
                Err(error) => notes.push(format!("{} isolation: {error}", isolation.name())),
            }
        }
        if let (Some(before), Some(after)) = (
            before,
            if track_changes {
                git_status(&cwd).await
            } else {
                None
            },
        ) {
            record.changed_files = changed_files(&before, &after);
            if !record.changed_files.is_empty() {
                let mutation = Mutation {
                    tool_name: "task".into(),
                    tool_call_id: record.id.clone(),
                    cwd: cwd.clone(),
                    files: record.changed_files.clone(),
                };
                notes.extend(self.options.hooks.run(&mutation).await);
            }
        }
        (self.finish(record, &outcome, notes), prompt)
    }

    fn finish(
        &self,
        mut record: TaskRecord,
        outcome: &RunOutcome,
        notes: Vec<String>,
    ) -> TaskRecord {
        record.exit_code = outcome.exit_code;
        record.error.clone_from(&outcome.error);
        let cancel_reason = lock(&self.cancelling).get(&record.id).cloned();
        // A cancel recorded by another process (task-control.md §2) is final too.
        let cancelled_elsewhere = self
            .options
            .state
            .load(&record.id)
            .filter(|stored| stored.status == TaskStatus::Cancelled);
        if let Some(stored) = &cancelled_elsewhere {
            record.error.clone_from(&stored.error);
        }
        record.status =
            if outcome.cancelled || cancel_reason.is_some() || cancelled_elsewhere.is_some() {
                TaskStatus::Cancelled
            } else if outcome.succeeded() {
                TaskStatus::Completed
            } else {
                TaskStatus::Failed
            };
        if let Some(Some(reason)) = cancel_reason {
            record.error = Some(reason);
        }
        if record.status == TaskStatus::Failed
            && let Some(error) = annotate(
                record.error.as_deref(),
                &self.options.state.read_log_tail(&record.id, 4_000),
                record.model.as_deref(),
            )
        {
            // task.md Delta D3: the remedy line for a credential failure.
            record.error = Some(error);
        }
        record.finished_at_ms = Some(now_ms());
        record.hook_notes = notes;
        {
            let _io = lock(&self.io);
            if let Some(stored) = self.options.state.load(&record.id) {
                // A foreground run promoted while it ran (task-integration.md §8) settles as a
                // background one; the pending list is only changed through `update`.
                record.background |= stored.background;
                record.pending_messages = stored.pending_messages;
            }
            if record.status == TaskStatus::Cancelled {
                // Cancel is final: the pending list is dropped with it.
                record.pending_messages.clear();
            }
            if record.quiet {
                // The task's group reports it: nothing is left to deliver later
                // (task-integration.md §5).
                record.delivered_at_ms = Some(now_ms());
            } else if !record.background {
                record.delivered_at_ms = Some(OWED_BY_CALL);
            }
            let _ = self.options.state.save(&record);
        }
        self.changed(&record);
        for observer in &self.options.observers {
            observer.finished_in(&record, &self.options.state);
        }
        record
    }

    /// After a run settled: decides each steering delivery written during the run from the
    /// child's transcript (task.md Delta D7), then starts the pending messages as one follow-up run
    /// (task-control.md §1, §1.1). Returns the next run, `None` when none follows; `settled` gets
    /// a note for each steer whose fate is uncertain.
    fn follow_up(&self, settled: &mut TaskRecord) -> Option<(TaskRecord, String)> {
        let written = lock(&self.steers).remove(&settled.id).unwrap_or_default();
        let transcript = self.transcript(settled);
        let mut reclaimed: Vec<PendingMessage> = Vec::new();
        let mut settled_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut act_on_received = false;
        let mut uncertain: Vec<String> = Vec::new();
        for steer in written {
            let present = steer.path.exists();
            let _ = std::fs::remove_file(&steer.path);
            let id = steer.message.id.clone();
            match transcript.as_ref().map(|t| t.admission(&id)) {
                Some(Admission::Answered) => {
                    settled_ids.insert(id);
                }
                Some(Admission::Unanswered) => {
                    settled_ids.insert(id);
                    act_on_received = true;
                }
                Some(Admission::NotAdmitted) => reclaimed.push(steer.message),
                None if present => reclaimed.push(steer.message),
                None => {
                    settled_ids.insert(id.clone());
                    uncertain.push(id);
                }
            }
        }
        if settled.status == TaskStatus::Cancelled
            || lock(&self.cancelling).contains_key(&settled.id)
        {
            return None;
        }
        let notes: Vec<String> = uncertain
            .iter()
            .map(|id| {
                format!(
                    "Steering message {id}: the child's transcript could not be read, so whether it was received is uncertain; it was not sent again."
                )
            })
            .collect();
        let result = self.update(&settled.id, |record| {
            record.hook_notes.extend(notes.iter().cloned());
            let notes_now = record.hook_notes.clone();
            record
                .pending_messages
                .retain(|message| !settled_ids.contains(&message.id));
            for message in reclaimed {
                if !record.pending_messages.iter().any(|m| m.id == message.id) {
                    record.pending_messages.push(message);
                }
            }
            drop_admitted(&mut record.pending_messages, transcript.as_ref());
            record
                .pending_messages
                .sort_by_key(|message| message.created_at);
            let mut texts: Vec<String> = std::mem::take(&mut record.pending_messages)
                .into_iter()
                .map(|message| message.text)
                .collect();
            if act_on_received {
                texts.insert(0, ACT_ON_RECEIVED.to_owned());
            }
            if texts.is_empty() {
                return (notes_now, Vec::new());
            }
            let background = record.background;
            prepare_next_run(record, background);
            (notes_now, texts)
        });
        let (record, (notes_now, texts)) = result.ok()?;
        settled.hook_notes = notes_now;
        (!texts.is_empty()).then(|| (record, texts.join("\n\n")))
    }

    /// Waits until `id` settles or `timeout` passes (`None` = no limit); returns the current
    /// record.
    pub async fn wait(&self, id: &str, timeout: Option<Duration>) -> Option<TaskRecord> {
        let receiver = lock(&self.live).get(id).map(|live| live.done.clone());
        if let Some(mut receiver) = receiver {
            let settled = receiver.wait_for(|done| *done);
            match timeout {
                Some(limit) => {
                    let _ = tokio::time::timeout(limit, settled).await;
                }
                None => {
                    let _ = settled.await;
                }
            }
        }
        self.get(id)
    }

    /// [`TaskManager::wait`] for a caller that returns the settled result itself (`task_output`
    /// with `wait`): a settled result it gets counts as delivered and is not also sent to the
    /// parent as a message. Dropped while it waits, it leaves the result to the background delivery.
    /// `call` is the tool call that returns it ([`Reader::returned`]).
    pub async fn wait_for_reader(
        &self,
        id: &str,
        timeout: Option<Duration>,
        call: Option<&ResultCall>,
    ) -> Option<TaskRecord> {
        let reader = self.reader(id);
        let record = self.wait(id, timeout).await?;
        if !record.status.is_active() {
            reader.returned(call);
        }
        Some(record)
    }

    /// Starts a foreground task and waits for its envelope.
    ///
    /// # Errors
    /// See [`TaskManager::start`].
    pub async fn run(
        self: &Arc<Self>,
        request: SpawnRequest,
        cancel: &CancelToken,
    ) -> Result<String, String> {
        let record = self.start(request)?;
        let reader = self.reader(&record.id);
        tokio::select! {
            _ = self.wait(&record.id, None) => {}
            () = cancel.cancelled() => {
                self.cancel(&record.id);
                let _ = self.wait(&record.id, Some(Duration::from_secs(10))).await;
            }
        }
        let text = self
            .result_text(&record.id)
            .ok_or_else(|| format!("task {} disappeared", record.id))?;
        reader.returned(None);
        Ok(text)
    }

    /// Active background tasks that `session_id` spawned at or after `since_ms` (Unix ms).
    pub fn background_jobs_of(&self, session_id: &str, since_ms: u64) -> Vec<TaskRecord> {
        self.list()
            .into_iter()
            .filter(|record| {
                record.background
                    && record.status.is_active()
                    && record.owner_session.as_deref() == Some(session_id)
                    && record.started_at_ms >= since_ms
            })
            .collect()
    }

    /// Cancels `job_id` when it is one of [`Self::background_jobs_of`] `session_id`; `false`
    /// otherwise, and when it could not be stopped.
    pub fn stop_background_job(&self, session_id: &str, job_id: &str) -> bool {
        let owned = self
            .background_jobs_of(session_id, 0)
            .iter()
            .any(|record| record.id == job_id);
        owned && self.try_cancel(job_id).is_ok()
    }

    /// Cancels `id`: a run owned here is stopped through its token; an orphaned running child
    /// (owned by an ended process) is signalled directly. Returns a status message.
    pub fn cancel(&self, id: &str) -> String {
        self.try_cancel(id).unwrap_or_else(|refused| refused)
    }

    /// [`Self::cancel`], with the status message of a run that could not be cancelled as the error.
    ///
    /// # Errors
    /// The child of the run was not stopped, or its record could not be saved. A later cancel tries
    /// again.
    pub fn try_cancel(&self, id: &str) -> Result<String, String> {
        let refused = |error| format!("Task {id} could not be cancelled: {error}");
        if let Some(stopped) = self.stop_live(id, terminate) {
            return stopped
                .map(|()| format!("Cancelling task {id}"))
                .map_err(refused);
        }
        let Some(record) = self.options.state.load(id) else {
            return Ok(unknown_task(id));
        };
        if !record.status.is_active() {
            return Ok(format!("Task {id} is already {}", record.status.as_str()));
        }
        self.cancel_orphan(&record, None, terminate)
            .map(|_| format!("Cancelled task {id}"))
            .map_err(refused)
    }

    /// Cancels a run owned by another process (running) or by none (interrupted), ending its child
    /// through `end`. Returns the number of dropped messages and whether a child was signalled.
    ///
    /// # Errors
    /// The child was not ended: the record stays as it is, so a later cancel tries again. Or the
    /// record could not be saved.
    pub(crate) fn cancel_orphan(
        &self,
        record: &TaskRecord,
        reason: Option<String>,
        end: impl FnOnce(u32) -> std::io::Result<()>,
    ) -> Result<(usize, bool), String> {
        let signalled = record.status == TaskStatus::Running && end_child(record, end)?;
        let (_, dropped) = self.update(&record.id, |stored| {
            let dropped = stored.pending_messages.len();
            stored.pending_messages.clear();
            stored.status = TaskStatus::Cancelled;
            stored.error = reason;
            stored.finished_at_ms = Some(now_ms());
            dropped
        })?;
        Ok((dropped, signalled))
    }
}

/// Resolves once the hold watched by `hold` is released (at once when there is none).
async fn released(mut hold: tokio::sync::watch::Receiver<Option<u64>>) {
    let _ = hold.wait_for(Option::is_none).await;
}

/// Whether the parent has the result of the settled `record`.
fn delivered(record: &TaskRecord) -> bool {
    record.delivered_at_ms.is_some_and(|at| at != OWED_BY_CALL)
}

/// Ends the child of `record` through `end`. The pid is signalled only while it is still this task's
/// child (task.md Delta D8); `false` when it is not.
fn end_child(
    record: &TaskRecord,
    end: impl FnOnce(u32) -> std::io::Result<()>,
) -> Result<bool, String> {
    let Some(pid) = record.pid.filter(|_| is_task_child(record)) else {
        return Ok(false);
    };
    end(pid).map_err(|error| format!("its process {pid} was not stopped: {error}"))?;
    Ok(true)
}

/// Whether the child of `record` still runs (checked off the runtime threads).
async fn child_alive(record: &TaskRecord) -> bool {
    let record = record.clone();
    tokio::task::spawn_blocking(move || is_task_child(&record))
        .await
        .unwrap_or(false)
}

/// Settles an active `record` whose child is gone from the child's transcript: a normal last turn
/// is `completed`, an errored or aborted one `failed`, none at all `interrupted`.
fn settle_orphan(record: &mut TaskRecord, sessions_dir: &Path) {
    let end = session_file(sessions_dir, &record.session_id)
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| last_run_end(&text));
    record.status = match end {
        Some(RunEnd::Finished) => TaskStatus::Completed,
        Some(RunEnd::Failed(error)) => {
            record.error = Some(
                error.unwrap_or_else(|| "the child's last turn ended with an error".to_owned()),
            );
            TaskStatus::Failed
        }
        None => TaskStatus::Interrupted,
    };
    record.finished_at_ms.get_or_insert_with(now_ms);
}

/// Drops pending entries whose id the child's transcript already holds (a steer recorded before
/// the parent restarted; task.md Delta D7).
fn drop_admitted(pending: &mut Vec<PendingMessage>, transcript: Option<&Transcript>) {
    if let Some(transcript) = transcript {
        pending.retain(|message| transcript.admission(&message.id) == Admission::NotAdmitted);
    }
}

/// Resets `record` for another run in the same session.
fn prepare_next_run(record: &mut TaskRecord, background: bool) {
    record.status = TaskStatus::Queued;
    record.runs += 1;
    record.background = background;
    record.set_child(None);
    record.exit_code = None;
    record.error = None;
    record.started_at_ms = now_ms();
    record.finished_at_ms = None;
    record.delivered_at_ms = None;
    record.changed_files.clear();
    record.hook_notes.clear();
}

/// Tells process `pid` to stop. On Unix a child mhc then stops its own commands and servers; on
/// Windows the whole tree is ended here, and the call returns when that is done.
///
/// # Errors
/// The system refused. A process that is already gone is a success.
#[cfg(unix)]
pub(crate) fn terminate(pid: u32) -> std::io::Result<()> {
    let raw = i32::try_from(pid).map_err(std::io::Error::other)?;
    match nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(raw),
        nix::sys::signal::Signal::SIGTERM,
    ) {
        Ok(()) | Err(nix::errno::Errno::ESRCH) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(windows)]
pub(crate) fn terminate(pid: u32) -> std::io::Result<()> {
    use maho_support::process_probe::{ProcessProbe, probe};
    let status = std::process::Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()?;
    // taskkill also fails for a process that is gone.
    if status.success() || probe(pid) == ProcessProbe::Dead {
        Ok(())
    } else {
        Err(std::io::Error::other(format!("taskkill failed: {status}")))
    }
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn terminate(_pid: u32) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::bundled_agents;
    use crate::runner::BoxFuture;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Writes `echo:<prompt>` as the output; prompts starting with `fail` exit 3, `wait` blocks
    /// until cancelled.
    struct FakeRunner {
        running: AtomicUsize,
        peak: AtomicUsize,
        specs: Mutex<Vec<RunSpec>>,
        /// One permit per run that reached the runner, so a test can await the runs it started.
        started: tokio::sync::Semaphore,
        /// When set, a finishing run waits for a permit here and keeps its concurrency slot.
        gate: Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    }

    impl Default for FakeRunner {
        fn default() -> Self {
            Self {
                running: AtomicUsize::default(),
                peak: AtomicUsize::default(),
                specs: Mutex::default(),
                started: tokio::sync::Semaphore::new(0),
                gate: Mutex::default(),
            }
        }
    }

    impl TaskRunner for FakeRunner {
        fn run<'a>(
            &'a self,
            spec: &'a RunSpec,
            cancel: CancelToken,
            on_start: Box<dyn FnOnce(Option<u32>) + Send + 'a>,
        ) -> BoxFuture<'a, RunOutcome> {
            Box::pin(async move {
                lock(&self.specs).push(spec.clone());
                on_start(Some(1));
                let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
                self.peak.fetch_max(now, Ordering::SeqCst);
                self.started.add_permits(1);
                let outcome = if spec.prompt.starts_with("wait") {
                    cancel.cancelled().await;
                    RunOutcome {
                        cancelled: true,
                        ..RunOutcome::default()
                    }
                } else {
                    let gate = lock(&self.gate).clone();
                    if let Some(gate) = gate {
                        let _ = gate.acquire().await;
                    }
                    std::fs::write(&spec.output_path, format!("echo:{}", spec.prompt))
                        .expect("out");
                    let code = if spec.prompt.starts_with("fail") {
                        3
                    } else {
                        0
                    };
                    RunOutcome {
                        exit_code: Some(code),
                        ..RunOutcome::default()
                    }
                };
                self.running.fetch_sub(1, Ordering::SeqCst);
                outcome
            })
        }
    }

    fn manager(dir: &Path, concurrency: usize) -> (Arc<TaskManager>, Arc<FakeRunner>) {
        let runner = Arc::new(FakeRunner::default());
        let settings = TaskSettings {
            concurrency,
            ..TaskSettings::default()
        };
        let manager = TaskManager::new(TaskManagerOptions {
            state: StateDir::new(dir.join("state")),
            settings,
            runner: Arc::clone(&runner) as Arc<dyn TaskRunner>,
            isolation: None,
            observers: Vec::new(),
            hooks: HookChain::default(),
            depth: 0,
        });
        (manager, runner)
    }

    fn request(dir: &Path, task: &str, background: bool) -> SpawnRequest {
        SpawnRequest {
            agent: bundled_agents().remove(0),
            task: task.to_owned(),
            context: None,
            name: Some("Job".into()),
            choice: ModelChoice {
                model: Some("p/m".into()),
                ..ModelChoice::default()
            },
            cwd: dir.to_path_buf(),
            background,
            isolated: false,
            group: None,
            pane: None,
            quiet: false,
            owner_session: None,
            root_session: None,
            owner_kind: None,
            options: TaskOptions::default(),
        }
    }

    #[tokio::test]
    async fn foreground_run_returns_envelope() {
        let dir = tempfile::tempdir().expect("tmp");
        let (manager, runner) = manager(dir.path(), 2);
        let mut req = request(dir.path(), "do the thing", false);
        req.context = Some("shared".into());
        let text = manager
            .run(req, &CancelToken::default())
            .await
            .expect("run");
        assert!(text.contains("status=\"completed\""), "{text}");
        assert!(
            text.contains("echo:# Context\nshared\n\n# Task\ndo the thing"),
            "{text}"
        );
        let spec = lock(&runner.specs)[0].clone();
        assert_eq!(spec.depth, 1);
        assert_eq!(spec.model.as_deref(), Some("p/m"));
        assert!(spec.system_prompt_file.is_some());
        let record = manager.get("Job").expect("record");
        assert_eq!(record.status, TaskStatus::Completed);
        assert_eq!(record.exit_code, Some(0));
    }

    /// task-integration.md §6 tests 1 and 3: a held session starts no queued task; a resume
    /// older than the pause does not release it, a matching one does.
    #[tokio::test]
    async fn held_session_starts_queued_tasks_after_release() {
        let dir = tempfile::tempdir().expect("tmp");
        let (manager, runner) = manager(dir.path(), 2);
        manager.hold(4);
        let record = manager
            .start(request(dir.path(), "job", true))
            .expect("start");
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert_eq!(runner.started.available_permits(), 0);
        assert_eq!(
            manager.get(&record.id).expect("record").status,
            TaskStatus::Queued
        );
        assert!(!manager.release(3));
        assert!(manager.is_held());
        assert!(manager.release(4));
        let _started = tokio::time::timeout(Duration::from_secs(5), runner.started.acquire())
            .await
            .expect("the run starts after the release")
            .expect("started permit");
        let settled = manager
            .wait(&record.id, Some(Duration::from_secs(5)))
            .await
            .expect("record");
        assert_eq!(settled.status, TaskStatus::Completed);
    }

    /// task-integration.md §5.1 step 1 and §8: a foreground result goes back as the tool result,
    /// which marks it delivered; a promoted run settles as a background one.
    #[tokio::test]
    async fn foreground_marked_delivered_and_promotion_survives_settle() {
        let dir = tempfile::tempdir().expect("tmp");
        let (manager, runner) = manager(dir.path(), 2);
        manager
            .run(
                request(dir.path(), "inline", false),
                &CancelToken::default(),
            )
            .await
            .expect("run");
        assert!(delivered(&manager.get("Job").expect("record")));

        let delivered: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink = Arc::clone(&delivered);
        manager.set_on_settled(Some(Arc::new(move |record, _| {
            lock(&sink).push(record.id.clone());
        })));
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *lock(&runner.gate) = Some(Arc::clone(&gate));
        let mut promoted = request(dir.path(), "promoted later", false);
        promoted.name = Some("Late".into());
        manager.start(promoted).expect("start");
        assert!(manager.promote("Late"));
        gate.add_permits(1);
        let settled = manager
            .wait("Late", Some(Duration::from_secs(5)))
            .await
            .expect("record");
        assert!(settled.background);
        assert!(settled.delivered_at_ms.is_none());
        assert_eq!(*lock(&delivered), ["Late"]);
        assert!(!manager.promote("Late"), "a settled run is not promoted");
    }

    /// A background result that a waiting `task_output` returns is not delivered again as a
    /// message; one nobody waits on still is.
    #[tokio::test]
    async fn a_result_returned_to_a_waiting_reader_is_not_delivered_again() {
        let dir = tempfile::tempdir().expect("tmp");
        let (manager, runner) = manager(dir.path(), 2);
        let delivered: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink = Arc::clone(&delivered);
        manager.set_on_settled(Some(Arc::new(move |record, _| {
            lock(&sink).push(record.id.clone());
        })));
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *lock(&runner.gate) = Some(Arc::clone(&gate));
        let read = manager
            .start(request(dir.path(), "read by task_output", true))
            .expect("start")
            .id;
        // `join!` polls the reader first, so it is registered before the run may settle.
        let (record, ()) = tokio::join!(
            manager.wait_for_reader(&read, Some(Duration::from_secs(5)), None),
            async { gate.add_permits(1) }
        );
        let record = record.expect("record");
        assert_eq!(record.status, TaskStatus::Completed);
        assert!(lock(&delivered).is_empty(), "{:?}", lock(&delivered));
        assert!(
            manager
                .get(&read)
                .expect("record")
                .delivered_at_ms
                .is_some()
        );

        let unread = manager
            .start(request(dir.path(), "nobody waits", true))
            .expect("start")
            .id;
        gate.add_permits(1);
        manager
            .wait(&unread, Some(Duration::from_secs(5)))
            .await
            .expect("record");
        assert_eq!(*lock(&delivered), [unread]);
    }

    /// A `task_output` wait that ends after the run settled but before it returned the result leaves
    /// the result to the background delivery.
    #[tokio::test]
    async fn a_result_an_aborted_wait_did_not_return_is_delivered() {
        let dir = tempfile::tempdir().expect("tmp");
        let (manager, runner) = manager(dir.path(), 2);
        let delivered: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink = Arc::clone(&delivered);
        manager.set_on_settled(Some(Arc::new(move |record, _| {
            lock(&sink).push(record.id.clone());
        })));
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *lock(&runner.gate) = Some(Arc::clone(&gate));
        let id = manager
            .start(request(dir.path(), "read by task_output", true))
            .expect("start")
            .id;
        let mut wait = Box::pin(manager.wait_for_reader(&id, None, None));
        tokio::select! {
            biased;
            _ = &mut wait => panic!("the run is held by the gate"),
            () = std::future::ready(()) => {}
        }
        gate.add_permits(1);
        manager
            .wait(&id, Some(Duration::from_secs(5)))
            .await
            .expect("record");
        assert!(lock(&delivered).is_empty(), "the wait may still return it");
        drop(wait);
        assert_eq!(*lock(&delivered), [id]);
    }

    /// A result its tool call returned is delivered as a message when the parent's run ends without
    /// having recorded that call, and not when it recorded it. Until then it is not marked, so a crash
    /// leaves it to the next start.
    #[tokio::test]
    async fn a_returned_result_the_session_did_not_record_is_delivered() {
        let dir = tempfile::tempdir().expect("tmp");
        let (manager, _runner) = manager(dir.path(), 2);
        let sent: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink = Arc::clone(&sent);
        manager.set_on_settled(Some(Arc::new(move |record, _| {
            lock(&sink).push(record.id.clone());
        })));
        let mut ids = Vec::new();
        for call in ["recorded", "dropped"] {
            let id = manager
                .start(request(dir.path(), call, false))
                .expect("start")
                .id;
            let call = ResultCall {
                session: "parent".into(),
                id: call.into(),
            };
            manager
                .wait_for_reader(&id, Some(Duration::from_secs(5)), Some(&call))
                .await
                .expect("record");
            ids.push(id);
        }
        let marked = |id: &str| delivered(&manager.get(id).expect("record"));
        assert!(!marked(&ids[0]) && !marked(&ids[1]));

        let found = |_: &[&str]| BTreeSet::from(["recorded".to_owned()]);
        manager.settle_returned("other", true, |_| panic!("not its calls"));
        manager.settle_returned("parent", false, found);
        assert!(marked(&ids[0]) && !marked(&ids[1]));
        assert!(lock(&sent).is_empty(), "the call may still be recorded");
        manager.settle_returned("parent", true, |_| BTreeSet::new());
        manager.settle_returned("parent", true, |_| panic!("nothing is left"));
        assert_eq!(*lock(&sent), [ids[1].clone()]);
    }

    /// A foreground result whose tool call ended with its process before returning it is delivered
    /// at the next start of the session, once.
    #[tokio::test]
    async fn a_foreground_result_its_call_never_returned_is_recovered() {
        let dir = tempfile::tempdir().expect("tmp");
        let (ended, _runner) = manager(dir.path(), 2);
        let mut unread = request(dir.path(), "settled before the crash", false);
        unread.owner_session = Some("parent".into());
        let id = ended.start(unread).expect("start").id;
        ended
            .wait(&id, Some(Duration::from_secs(5)))
            .await
            .expect("record");

        let (restarted, _runner) = manager(dir.path(), 2);
        let delivered: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink = Arc::clone(&delivered);
        restarted.set_on_settled(Some(Arc::new(move |record, text| {
            assert!(text.contains("echo:settled before the crash"), "{text}");
            lock(&sink).push(record.id.clone());
        })));
        assert_eq!(restarted.recover("parent"), [id.as_str()]);
        assert_eq!(*lock(&delivered), [id.as_str()]);
        restarted.mark_delivered(std::slice::from_ref(&id));
        assert!(restarted.recover("parent").is_empty());
        // A record from before the marker says nothing about its call, which did return the result.
        restarted
            .update(&id, |record| {
                record.background = false;
                record.delivered_at_ms = None;
            })
            .expect("update");
        assert!(restarted.recover("parent").is_empty());
    }

    #[tokio::test]
    async fn background_concurrency_delivery_and_resume() {
        let dir = tempfile::tempdir().expect("tmp");
        let (manager, runner) = manager(dir.path(), 2);
        let delivered: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink = Arc::clone(&delivered);
        manager.set_on_settled(Some(Arc::new(move |record, text| {
            assert!(text.contains(&record.id));
            lock(&sink).push(record.id.clone());
        })));
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *lock(&runner.gate) = Some(Arc::clone(&gate));
        let ids: Vec<String> = (0..4)
            .map(|i| {
                manager
                    .start(request(dir.path(), &format!("job {i}"), true))
                    .expect("start")
                    .id
            })
            .collect();
        assert_eq!(ids, ["Job", "Job-2", "Job-3", "Job-4"]);
        // Both slots are parked inside the runner, so the observed peak is deterministic. The
        // permits are held for the rest of the test: dropping one returns it to the semaphore, which
        // would let a single run satisfy both awaits.
        let mut reached = Vec::new();
        for _ in 0..2 {
            reached.push(
                tokio::time::timeout(Duration::from_secs(5), runner.started.acquire())
                    .await
                    .expect("two runs reached the runner")
                    .expect("started permit"),
            );
        }
        assert_eq!(runner.peak.load(Ordering::SeqCst), 2);
        gate.add_permits(4);
        for id in &ids {
            let record = manager
                .wait(id, Some(Duration::from_secs(5)))
                .await
                .expect("record");
            assert_eq!(record.status, TaskStatus::Completed);
        }
        assert_eq!(lock(&delivered).len(), 4);
        let session = manager.get("Job").expect("record").session_id;
        let resumed = manager.resume("Job", Some("more"), false).expect("resume");
        assert_eq!(resumed.runs, 2);
        let record = manager
            .wait("Job", Some(Duration::from_secs(5)))
            .await
            .expect("record");
        assert_eq!(record.status, TaskStatus::Completed);
        assert_eq!(record.session_id, session);
        assert_eq!(manager.state().read_output("Job"), "echo:more");
        let last = lock(&runner.specs).last().cloned().expect("spec");
        assert_eq!(last.session_id, session);
        assert_eq!(manager.list().len(), 4);
    }

    /// task-integration.md §16 test 1: with `global_concurrency: 1`, a second manager's task
    /// only reaches the runner after the first manager's task settled.
    #[tokio::test]
    async fn global_concurrency_spans_managers() {
        let dir = tempfile::tempdir().expect("tmp");
        let runner = Arc::new(FakeRunner::default());
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *lock(&runner.gate) = Some(Arc::clone(&gate));
        let settings = TaskSettings {
            concurrency: 0,
            global_concurrency: 1,
            ..TaskSettings::default()
        };
        let managers: Vec<Arc<TaskManager>> = ["one", "two"]
            .iter()
            .map(|name| {
                TaskManager::new(TaskManagerOptions {
                    state: StateDir::new(dir.path().join(name)),
                    settings: settings.clone(),
                    runner: Arc::clone(&runner) as Arc<dyn TaskRunner>,
                    isolation: None,
                    observers: Vec::new(),
                    hooks: HookChain::default(),
                    depth: 0,
                })
            })
            .collect();
        let first = managers[0]
            .start(request(dir.path(), "first", true))
            .expect("start");
        let _first_started = tokio::time::timeout(Duration::from_secs(5), runner.started.acquire())
            .await
            .expect("the first run reached the runner")
            .expect("permit");
        let second = managers[1]
            .start(request(dir.path(), "second", true))
            .expect("start");
        gate.add_permits(1);
        let settled = managers[0]
            .wait(&first.id, Some(Duration::from_secs(5)))
            .await
            .expect("record");
        assert_eq!(settled.status, TaskStatus::Completed);
        gate.add_permits(1);
        let settled = managers[1]
            .wait(&second.id, Some(Duration::from_secs(5)))
            .await
            .expect("record");
        assert_eq!(settled.status, TaskStatus::Completed);
        assert_eq!(runner.peak.load(Ordering::SeqCst), 1);
    }

    /// task-integration.md §9 tests 1-3 and 5 at the manager: description, summary, skill block
    /// and tool allowlist reach the record and the child.
    #[tokio::test]
    async fn task_options_reach_the_record_and_the_child() {
        let dir = tempfile::tempdir().expect("tmp");
        let (manager, runner) = manager(dir.path(), 1);
        let mut req = request(dir.path(), "the task text", false);
        req.options = TaskOptions {
            description: Some("Fix login".into()),
            task_summary: Some("s".repeat(80)),
            tools: Some(vec!["read".into(), "grep".into()]),
            skill_prefix: "# Skill: s\n\nBody\n\n# Task\n\n".into(),
            isolation: IsolationOverrides::default(),
            env: std::collections::BTreeMap::from([("SOME_SETTING".into(), "on".into())]),
            session_id: Some("chosen-session".into()),
        };
        manager
            .run(req, &CancelToken::default())
            .await
            .expect("run");
        let record = manager.get("Job").expect("record");
        assert_eq!(record.description, "Fix login");
        assert_eq!(
            record.task_summary.as_deref().map(str::len),
            Some(SUMMARY_CHARS)
        );
        assert_eq!(
            record.tools.as_deref(),
            Some(&["read".to_owned(), "grep".to_owned()][..])
        );
        let spec = lock(&runner.specs)[0].clone();
        assert_eq!(spec.env.get("SOME_SETTING").map(String::as_str), Some("on"));
        assert_eq!(spec.session_id, "chosen-session");
        assert!(
            spec.prompt
                .starts_with("# Skill: s\n\nBody\n\n# Task\n\nthe task text"),
            "{}",
            spec.prompt
        );
        assert_eq!(
            spec.tools.as_deref(),
            Some(&["read".to_owned(), "grep".to_owned()][..])
        );
    }

    /// delegation-defaults.md §3.2: a `task_summary` stands in for a missing description (cut with
    /// an ellipsis past 80 characters); without either the first line of the task is used.
    #[test]
    fn description_falls_back_to_the_summary_then_the_task() {
        let options = |description: Option<&str>, summary: Option<&str>| TaskOptions {
            description: description.map(str::to_owned),
            task_summary: summary.map(str::to_owned),
            ..TaskOptions::default()
        };
        let long = "s".repeat(120);
        let from_summary = describe(&options(None, Some(&long)), "first line\nsecond");
        assert_eq!(from_summary.chars().count(), SUMMARY_DESCRIPTION_CHARS);
        assert!(from_summary.ends_with('\u{2026}'));
        assert_eq!(describe(&options(None, Some("short")), "task"), "short");
        assert_eq!(
            describe(&options(Some("Fix login"), Some("short")), "task"),
            "Fix login"
        );
        assert_eq!(
            describe(&options(None, None), "first line\nsecond"),
            "first line"
        );
    }

    #[tokio::test]
    async fn failure_cancel_and_isolation() {
        let dir = tempfile::tempdir().expect("tmp");
        let (manager, runner) = manager(dir.path(), 0);
        let text = manager
            .run(
                request(dir.path(), "fail now", false),
                &CancelToken::default(),
            )
            .await
            .expect("run");
        assert!(text.contains("failed (exit 3)"), "{text}");
        // Consume the foreground run's permit so the wait below can only be satisfied by the
        // background run reaching the runner. The permit is held, not dropped, or the background
        // acquire would immediately take it back.
        let _foreground_permit = runner.started.try_acquire().expect("foreground run permit");

        let record = manager
            .start(request(dir.path(), "wait forever", true))
            .expect("start");
        let _background_permit =
            tokio::time::timeout(Duration::from_secs(5), runner.started.acquire())
                .await
                .expect("the run reached the runner")
                .expect("started permit");
        assert!(manager.resume(&record.id, None, false).is_err());
        assert!(manager.cancel(&record.id).starts_with("Cancelling"));
        let record = manager
            .wait(&record.id, Some(Duration::from_secs(5)))
            .await
            .expect("record");
        assert_eq!(record.status, TaskStatus::Cancelled);
        assert!(manager.cancel(&record.id).contains("already cancelled"));
        assert!(manager.cancel("nope").starts_with("Unknown"));

        let mut isolated = request(dir.path(), "x", false);
        isolated.isolated = true;
        assert!(manager.start(isolated).is_err());
    }

    /// A running task whose child is a real shell, so that a cancel gets as far as ending it. The
    /// shell ends by itself when its stdin closes.
    #[cfg(unix)]
    fn running_task(manager: &TaskManager, id: &str) -> (TaskRecord, std::process::Child) {
        use std::io::BufRead;
        let session = format!("{id}-session");
        let mut child = std::process::Command::new("sh")
            .args(["-c", "echo ready; read _", "--session-id", &session])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("sh");
        // The line proves that the command line is the one of the shell.
        let mut ready = String::new();
        std::io::BufReader::new(child.stdout.take().expect("stdout"))
            .read_line(&mut ready)
            .expect("ready");
        let mut record = crate::record::sample(id);
        record.session_id = session;
        record.set_child(Some(&ChildProcess::started_now(child.id())));
        manager.state().save(&record).expect("save");
        (record, child)
    }

    /// A refused cancel of a re-attached run leaves nothing behind: the run can still end by itself,
    /// and the next cancel tries again.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_refused_cancel_of_a_followed_run_is_reported_and_tried_again() {
        let dir = tempfile::tempdir().expect("tmp");
        let (manager, _runner) = manager(dir.path(), 1);
        for (id, cancel_again, status) in [
            ("Ends", false, TaskStatus::Interrupted),
            ("Again", true, TaskStatus::Cancelled),
        ] {
            let (record, mut child) = running_task(&manager, id);
            manager.reattach(record);
            let refused =
                manager.stop_live(id, |_| Err(std::io::ErrorKind::PermissionDenied.into()));
            let again = cancel_again.then(|| manager.stop_live(id, terminate));
            drop(child.stdin.take());
            child.wait().expect("wait");
            let settled = tokio::time::timeout(Duration::from_secs(10), manager.wait(id, None))
                .await
                .expect("bounded wait")
                .expect("record");

            assert!(matches!(refused, Some(Err(_))), "{refused:?}");
            assert!(matches!(again, None | Some(Some(Ok(())))), "{again:?}");
            assert_eq!(settled.status, status, "{id}");
        }
    }

    /// `task.stall_notice_ms` after a restart: a background child an ended process left running is
    /// reported once when it shows no activity for the limit, and it is not stopped. The paused
    /// clock stands still while a liveness check looks at the real process.
    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn a_silent_reattached_child_is_reported_once_and_left_running() {
        let dir = tempfile::tempdir().expect("tmp");
        let (mut manager, _runner) = manager(dir.path(), 1);
        let limit = REATTACH_CHECK * 3;
        let options = &mut Arc::get_mut(&mut manager).expect("sole handle").options;
        options.settings.stall_notice = limit;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        manager.set_on_stalled(Arc::new(move |record: &TaskRecord, _: &str| {
            let _ = tx.send(record.id.clone());
            MessageDeliveryReceipt::delivered()
        }));
        let (mut record, mut child) = running_task(&manager, "Silent");
        record.background = true;
        record.owner_session = Some("parent".into());
        manager.state().save(&record).expect("save");

        let started = tokio::time::Instant::now();
        assert!(manager.recover("parent").is_empty(), "not re-attached");
        let told = tokio::time::timeout(limit * 2, rx.recv()).await;
        assert_eq!(told.expect("a notice").as_deref(), Some("Silent"));
        assert!(started.elapsed() >= limit);
        assert!(
            tokio::time::timeout(limit * 2, rx.recv()).await.is_err(),
            "one silence was reported twice"
        );

        assert!(manager.get("Silent").expect("record").status.is_active());
        drop(child.stdin.take());
        let ended = child.wait().expect("wait");
        assert!(ended.code().is_some(), "the child was killed: {ended}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_refused_kill_leaves_the_task_running() {
        let dir = tempfile::tempdir().expect("tmp");
        let (manager, _runner) = manager(dir.path(), 1);
        let (record, mut child) = running_task(&manager, "Refused");

        let refused = manager.cancel_orphan(&record, None, |_| {
            Err(std::io::ErrorKind::PermissionDenied.into())
        });
        let kept = manager.get("Refused").expect("record");
        let cancelled = manager.cancel_orphan(&record, None, terminate);
        // Ended before the assertions, so that a failing one leaves no process.
        drop(child.stdin.take());
        child.wait().expect("wait");

        assert_eq!(
            refused,
            Err(format!(
                "its process {} was not stopped: permission denied",
                child.id()
            ))
        );
        assert_eq!(kept.status, TaskStatus::Running);
        assert_eq!(cancelled, Ok((0, true)));
        assert_eq!(
            manager.get("Refused").expect("record").status,
            TaskStatus::Cancelled
        );
    }

    #[tokio::test]
    async fn orphaned_records_become_interrupted() {
        let dir = tempfile::tempdir().expect("tmp");
        let (manager, _runner) = manager(dir.path(), 1);
        let mut record = crate::record::sample("Old");
        record.pid = None;
        manager.state().save(&record).expect("save");
        assert_eq!(
            manager.get("Old").expect("record").status,
            TaskStatus::Interrupted
        );
        let text = manager.result_text("Old").expect("text");
        assert!(text.contains("status=\"interrupted\""));
    }

    /// A reader between the save of a starting run and its entry in `live` used to mark the run
    /// interrupted, and whoever was told so never heard of its real end.
    #[tokio::test]
    async fn a_run_that_starts_is_never_read_as_interrupted() {
        let dir = tempfile::tempdir().expect("tmp");
        let (manager, _runner) = manager(dir.path(), 1);
        let mut record = crate::record::sample("Job");
        record.pid = None;
        record.status = TaskStatus::Queued;
        let read = {
            // What `start` and `resume` do, stopped between their two steps.
            let _io = lock(&manager.io);
            manager.state().save(&record).expect("save");
            let (answer, read) = std::sync::mpsc::channel();
            let reader = Arc::clone(&manager);
            std::thread::spawn(move || {
                answer.send(reader.get("Job")).expect("answer");
                answer.send(reader.list().pop()).expect("answer");
            });
            read.recv_timeout(Duration::from_millis(200))
                .expect_err("a start under way was judged");
            manager.launch(record, "x".to_owned(), None);
            read
        };
        for _ in 0..2 {
            let seen = read.recv_timeout(Duration::from_secs(10)).expect("answer");
            assert_ne!(seen.expect("record").status, TaskStatus::Interrupted);
        }
    }

    #[derive(Default)]
    struct Seen(Mutex<Vec<String>>);

    impl TaskObserver for Seen {
        fn started_in(&self, record: &TaskRecord, state: &StateDir) {
            let log = state.log_path(&record.id);
            lock(&self.0).push(format!(
                "start {} {}",
                record.id,
                log.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            ));
        }
        fn finished(&self, record: &TaskRecord) {
            lock(&self.0).push(format!("finish {} {}", record.id, record.status.as_str()));
        }
    }

    #[tokio::test]
    async fn observers_group_and_quiet_delivery() {
        let dir = tempfile::tempdir().expect("tmp");
        let seen = Arc::new(Seen::default());
        let manager = TaskManager::new(TaskManagerOptions {
            state: StateDir::new(dir.path().join("state")),
            settings: TaskSettings::default(),
            runner: Arc::new(FakeRunner::default()),
            isolation: None,
            observers: vec![Arc::clone(&seen) as Arc<dyn TaskObserver>],
            hooks: HookChain::default(),
            depth: 0,
        });
        let delivered: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink = Arc::clone(&delivered);
        manager.set_on_settled(Some(Arc::new(move |record, _| {
            lock(&sink).push(record.id.clone())
        })));
        let mut quiet = request(dir.path(), "q", true);
        quiet.name = Some("Quiet".into());
        quiet.group = Some("crew".into());
        quiet.quiet = true;
        let loud = request(dir.path(), "l", true);
        manager.start(quiet).expect("start");
        manager.start(loud).expect("start");
        for id in ["Quiet", "Job"] {
            manager
                .wait(id, Some(Duration::from_secs(5)))
                .await
                .expect("record");
        }
        assert_eq!(*lock(&delivered), ["Job"]);
        let record = manager.get("Quiet").expect("record");
        assert_eq!(record.group.as_deref(), Some("crew"));
        assert!(record.quiet);
        let events = lock(&seen.0).clone();
        assert!(
            events.contains(&"start Quiet Quiet.log".to_owned()),
            "{events:?}"
        );
        assert!(
            events.contains(&"finish Job completed".to_owned()),
            "{events:?}"
        );
        let stored = std::fs::read_to_string(manager.state().record_path("Job")).expect("json");
        assert!(
            !stored.contains("\"quiet\"") && !stored.contains("\"group\""),
            "{stored}"
        );
    }

    /// Runs `git_status` in a child process that inherits `GIT_DIR` of an unrelated repository.
    #[tokio::test]
    async fn git_status_reads_the_task_folder_not_an_inherited_repository() {
        const FOLDER: &str = "MHC_TEST_TASK_FOLDER";
        if let Some(folder) = std::env::var_os(FOLDER) {
            assert_eq!(
                git_status(Path::new(&folder)).await,
                Some(BTreeSet::from(["?? new.txt".to_owned()]))
            );
            return;
        }
        let dir = tempfile::tempdir().expect("dir");
        for name in ["own", "decoy"] {
            let folder = dir.path().join(name);
            std::fs::create_dir(&folder).expect("folder");
            let init = std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(&folder)
                .status()
                .expect("git");
            assert!(init.success());
        }
        std::fs::write(dir.path().join("own/new.txt"), "x").expect("file");
        let child = std::process::Command::new(std::env::current_exe().expect("test program"))
            .args([
                "--exact",
                "manager::tests::git_status_reads_the_task_folder_not_an_inherited_repository",
                "--nocapture",
            ])
            .env(FOLDER, dir.path().join("own"))
            .env("GIT_DIR", dir.path().join("decoy/.git"))
            .env("GIT_WORK_TREE", dir.path().join("decoy"))
            .output()
            .expect("child");
        assert!(child.status.success(), "{child:?}");
    }

    #[test]
    fn porcelain_diff() {
        let before: BTreeSet<String> = [" M a.rs".to_owned()].into();
        let after = status_entries(
            " M a.rs\0?? b.rs\0R  d.rs\0c.rs\0?? e -> f.rs\0?? \u{d55c}\u{ae00} \u{d30c}\u{c77c}.txt\0",
        );
        assert_eq!(
            changed_files(&before, &after),
            [
                "b.rs",
                "e -> f.rs",
                "\u{d55c}\u{ae00} \u{d30c}\u{c77c}.txt",
                "d.rs"
            ]
        );
        assert!(status_entries("").is_empty());
    }

    #[tokio::test]
    async fn changed_files_keep_their_real_names() {
        let dir = tempfile::tempdir().expect("dir");
        let git = |args: &[&str]| {
            let mut command = std::process::Command::new("git");
            maho_support::clear_repository_env(&mut command);
            let status = command
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .current_dir(dir.path())
                .status()
                .expect("git");
            assert!(status.success(), "git {args:?}");
        };
        git(&["init", "-q"]);
        std::fs::write(dir.path().join("old name.txt"), "content\n").expect("file");
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "first"]);
        let before = git_status(dir.path()).await.expect("status");
        git(&["mv", "old name.txt", "new name.txt"]);
        let korean = "\u{d55c}\u{ae00} \u{d30c}\u{c77c}.txt";
        std::fs::write(dir.path().join(korean), "x").expect("file");
        // Windows allows no `>` in a name.
        let mut expected = vec![korean, "new name.txt"];
        if cfg!(unix) {
            std::fs::write(dir.path().join("a -> b.txt"), "x").expect("file");
            expected.insert(0, "a -> b.txt");
        }
        let after = git_status(dir.path()).await.expect("status");
        assert_eq!(changed_files(&before, &after), expected);
    }

    /// Needs a permit of `release` to end after it was cancelled.
    struct SlowStopRunner {
        started: tokio::sync::Semaphore,
        release: tokio::sync::Semaphore,
    }

    impl TaskRunner for SlowStopRunner {
        fn run<'a>(
            &'a self,
            _spec: &'a RunSpec,
            cancel: CancelToken,
            on_start: Box<dyn FnOnce(Option<u32>) + Send + 'a>,
        ) -> BoxFuture<'a, RunOutcome> {
            Box::pin(async move {
                on_start(None);
                self.started.add_permits(1);
                cancel.cancelled().await;
                let _ = self.release.acquire().await;
                RunOutcome {
                    cancelled: true,
                    ..RunOutcome::default()
                }
            })
        }
    }

    /// A child that takes time to stop shows as stopping at once, and its session cannot be
    /// resumed before it ended.
    #[tokio::test]
    async fn a_cancelled_run_shows_that_it_is_stopping() {
        const LIMIT: Duration = Duration::from_secs(30);
        let dir = tempfile::tempdir().expect("tmp");
        let runner = Arc::new(SlowStopRunner {
            started: tokio::sync::Semaphore::new(0),
            release: tokio::sync::Semaphore::new(0),
        });
        let manager = TaskManager::new(TaskManagerOptions {
            state: StateDir::new(dir.path().join("state")),
            settings: TaskSettings::default(),
            runner: Arc::clone(&runner) as Arc<dyn TaskRunner>,
            isolation: None,
            observers: Vec::new(),
            hooks: HookChain::default(),
            depth: 0,
        });
        let (stopping_tx, mut stopping_rx) = tokio::sync::mpsc::unbounded_channel();
        manager.set_change_listener(
            "test",
            Some(Arc::new(move |record: &TaskRecord| {
                if record.activity.as_deref() == Some(STOPPING) {
                    let _ = stopping_tx.send(record.status);
                }
            })),
        );
        let id = manager
            .start(request(dir.path(), "work", true))
            .expect("start")
            .id;
        let _started = tokio::time::timeout(LIMIT, runner.started.acquire())
            .await
            .expect("started in time")
            .expect("permit");
        manager.cancel(&id);
        let status = tokio::time::timeout(LIMIT, stopping_rx.recv())
            .await
            .expect("shown in time");
        assert_eq!(status, Some(TaskStatus::Running));
        assert!(manager.resume(&id, None, true).is_err());

        runner.release.add_permits(1);
        let record = manager.wait(&id, Some(LIMIT)).await.expect("record");
        assert_eq!(record.status, TaskStatus::Cancelled);
        assert_eq!(record.activity, None);
    }

    struct CancelBeforeStartRunner {
        state: StateDir,
    }

    impl TaskRunner for CancelBeforeStartRunner {
        fn run<'a>(
            &'a self,
            spec: &'a RunSpec,
            _cancel: CancelToken,
            on_start: Box<dyn FnOnce(Option<u32>) + Send + 'a>,
        ) -> BoxFuture<'a, RunOutcome> {
            Box::pin(async move {
                if let Some(mut record) = self.state.load(&spec.task_id) {
                    record.status = TaskStatus::Cancelled;
                    let _ = self.state.save(&record);
                }
                on_start(Some(42));
                std::fs::write(&spec.output_path, "echo:done").expect("out");
                RunOutcome {
                    exit_code: Some(0),
                    ..RunOutcome::default()
                }
            })
        }
    }

    #[tokio::test]
    async fn on_start_does_not_overwrite_cancelled_status() {
        let dir = tempfile::tempdir().expect("tmp");
        let state = StateDir::new(dir.path().join("state"));
        let runner = Arc::new(CancelBeforeStartRunner {
            state: state.clone(),
        });
        let manager = TaskManager::new(TaskManagerOptions {
            state,
            settings: TaskSettings::default(),
            runner: runner as Arc<dyn TaskRunner>,
            isolation: None,
            observers: Vec::new(),
            hooks: HookChain::default(),
            depth: 0,
        });
        let req = request(dir.path(), "test task", false);
        let _ = manager.run(req, &CancelToken::default()).await;
        let record = manager.get("Job").expect("record");
        assert_eq!(record.status, TaskStatus::Cancelled);
        assert_eq!(record.pid, Some(42));
    }

    /// RevTask #3: a run queued on a busy provider holds no manager slot, so a run of another
    /// provider starts on the free slot.
    #[tokio::test]
    async fn provider_wait_does_not_hold_a_slot() {
        // Given two slots and provider `order-x` bounded to one run, with one `order-x` run going.
        let dir = tempfile::tempdir().expect("tmp");
        let runner = Arc::new(FakeRunner::default());
        let manager = TaskManager::new(TaskManagerOptions {
            state: StateDir::new(dir.path().join("state")),
            settings: TaskSettings {
                concurrency: 2,
                global_concurrency: 0,
                provider_concurrency: [("order-x".to_owned(), 1)].into(),
                ..TaskSettings::default()
            },
            runner: Arc::clone(&runner) as Arc<dyn TaskRunner>,
            isolation: None,
            observers: Vec::new(),
            hooks: HookChain::default(),
            depth: 0,
        });
        let job = |name: &str, model: &str| {
            let mut req = request(dir.path(), "wait", true);
            req.name = Some(name.to_owned());
            req.choice.model = Some(model.to_owned());
            req
        };
        manager.start(job("X1", "order-x/a")).expect("start");
        let bounded = Duration::from_secs(10);
        tokio::time::timeout(bounded, runner.started.acquire())
            .await
            .expect("first run starts")
            .expect("permit")
            .forget();
        // When a second `order-x` run is queued before an `order-y` run.
        manager.start(job("X2", "order-x/b")).expect("start");
        manager.start(job("Y1", "order-y/a")).expect("start");
        // Then the `order-y` run starts on the second slot.
        tokio::time::timeout(bounded, runner.started.acquire())
            .await
            .expect("the other provider's run starts")
            .expect("permit")
            .forget();
        let models: Vec<Option<String>> = lock(&runner.specs)
            .iter()
            .map(|spec| spec.model.clone())
            .collect();
        assert_eq!(
            models,
            [Some("order-x/a".to_owned()), Some("order-y/a".to_owned())]
        );
        for id in ["X1", "X2", "Y1"] {
            manager.cancel(id);
        }
    }

    /// RevTask #2: a re-attached foreground run counts as background work while it runs, and its
    /// listeners hear once more after it left `live`, so a wake source never stays stuck on a quiet
    /// task that delivers nothing.
    #[tokio::test]
    async fn reattached_run_counts_while_running_and_drains_after_leaving_live() {
        // Given a running foreground quiet record left by an ended process of `parent`.
        let dir = tempfile::tempdir().expect("tmp");
        let (manager, _) = manager(dir.path(), 2);
        let mut record = crate::record::sample("Quiet");
        record.quiet = true;
        record.owner_session = Some("parent".into());
        manager.state().save(&record).expect("save");
        let seen: Arc<Mutex<Vec<(TaskStatus, bool, bool)>>> = Arc::default();
        let sink = Arc::clone(&seen);
        let weak = Arc::downgrade(&manager);
        manager.set_change_listener(
            "probe",
            Some(Arc::new(move |record: &TaskRecord| {
                let live = weak
                    .upgrade()
                    .is_some_and(|manager| manager.live_here(&record.id));
                lock(&sink).push((record.status, record.background, live));
            })),
        );
        // When it is re-attached and its child is found gone.
        manager.reattach(record);
        let settled = tokio::time::timeout(Duration::from_secs(10), manager.wait("Quiet", None))
            .await
            .expect("bounded wait")
            .expect("record");
        // Then it was background work while still running, and the last notice came after it
        // left `live`.
        assert!(settled.background);
        let seen = lock(&seen).clone();
        assert_eq!(
            seen.first(),
            Some(&(TaskStatus::Running, true, true)),
            "{seen:?}"
        );
        assert_eq!(
            seen.last(),
            Some(&(TaskStatus::Interrupted, true, false)),
            "{seen:?}"
        );
    }

    #[test]
    fn unbind_session_evicts_when_idle_and_drops_callbacks() {
        let dir = tempfile::tempdir().expect("tmp");
        let manager = TaskManager::new(TaskManagerOptions {
            state: StateDir::new(dir.path().join("state")),
            settings: TaskSettings::default(),
            runner: Arc::new(FakeRunner::default()),
            isolation: None,
            observers: Vec::new(),
            hooks: HookChain::default(),
            depth: 0,
        });
        let marker = Arc::new(1u8);
        let weak = Arc::downgrade(&marker);
        let m1 = Arc::clone(&marker);
        manager.set_change_listener(
            "updated:sess-1",
            Some(Arc::new(move |_| {
                let _keep = &m1;
            })),
        );
        let m2 = Arc::clone(&marker);
        manager.set_on_stalled(Arc::new(move |_, _| {
            let _keep = &m2;
            MessageDeliveryReceipt::delivered()
        }));
        drop(marker);
        assert_eq!(weak.strong_count(), 2);
        assert!(manager.unbind_session("sess-1", "spend", "updated:sess-1"));
        assert_eq!(weak.strong_count(), 0);
    }

    #[tokio::test]
    async fn unbind_session_preserves_running_task_and_delivers_on_reopen() {
        const LIMIT: Duration = Duration::from_secs(10);
        struct GatedRunner {
            started: tokio::sync::Semaphore,
            release: tokio::sync::Semaphore,
        }
        impl TaskRunner for GatedRunner {
            fn run<'a>(
                &'a self,
                _spec: &'a RunSpec,
                _cancel: CancelToken,
                on_start: Box<dyn FnOnce(Option<u32>) + Send + 'a>,
            ) -> BoxFuture<'a, RunOutcome> {
                Box::pin(async move {
                    on_start(None);
                    self.started.add_permits(1);
                    let _ = self.release.acquire().await;
                    RunOutcome {
                        exit_code: Some(0),
                        ..RunOutcome::default()
                    }
                })
            }
        }
        let dir = tempfile::tempdir().expect("tmp");
        let runner = Arc::new(GatedRunner {
            started: tokio::sync::Semaphore::new(0),
            release: tokio::sync::Semaphore::new(0),
        });
        let manager = TaskManager::new(TaskManagerOptions {
            state: StateDir::new(dir.path().join("state")),
            settings: TaskSettings::default(),
            runner: Arc::clone(&runner) as Arc<dyn TaskRunner>,
            isolation: None,
            observers: Vec::new(),
            hooks: HookChain::default(),
            depth: 0,
        });
        let old_marker = Arc::new(1u8);
        let old_weak = Arc::downgrade(&old_marker);
        let keep = Arc::clone(&old_marker);
        manager.set_on_stalled(Arc::new(move |_, _| {
            let _keep = &keep;
            MessageDeliveryReceipt::delivered()
        }));
        drop(old_marker);

        let mut req = request(dir.path(), "outlive", true);
        req.owner_session = Some("sess-1".to_owned());
        let id = manager.start(req).expect("start").id;
        let _ = tokio::time::timeout(LIMIT, runner.started.acquire())
            .await
            .expect("started")
            .expect("permit");

        // Closing the session detaches old callbacks but keeps the manager alive while the task runs.
        assert!(!manager.unbind_session("sess-1", "spend", "updated:sess-1"));
        assert_eq!(old_weak.strong_count(), 0);

        // Task finishes while session is closed; record persists undelivered.
        runner.release.add_permits(1);
        let finished = manager.wait(&id, Some(LIMIT)).await.expect("finished");
        assert_eq!(finished.status, TaskStatus::Completed);
        assert!(finished.delivered_at_ms.is_none());

        // Reopen / resume recovers and delivers the undelivered result on the new callback.
        let delivered = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = Arc::clone(&delivered);
        manager.set_on_settled(Some(Arc::new(move |record, _| {
            lock(&sink).push(record.id.clone());
        })));
        let recovered = manager.recover("sess-1");
        assert_eq!(recovered, vec![id.clone()]);
        assert_eq!(*lock(&delivered), vec![id]);
    }
}
