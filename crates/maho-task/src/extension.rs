//! The delegation tools on the maho extension API: `task` (spawn one or a batch, foreground or
//! background), `task_output` (retrieve or wait for a result), `task_list`, `task_resume`,
//! `task_cancel`, and the `/tasks` command. Background results are delivered back to the session
//! as a steer when they settle (task-integration.md §4), held while the session is held (§6), and
//! picked up again when the session restarts (§5).
use crate::agents::{DEFAULT_AGENT, Discovery, PLAN_REVIEWER, discover, plan_target};
use crate::control::{self, Caller, ContextUi, GatewaySteer, SteerChannel};
use crate::ids::unknown_task;
use crate::isolation::{IsolationOverrides, TaskObserver, WorkspaceIsolation};
use crate::manager::{
    AllowedProvidersSource, ResultCall, SpawnRequest, TaskManager, TaskManagerOptions, TaskOptions,
};
use crate::models::{
    CatalogModel, CategoryUnavailable, ModelContext, ModelRequest, category_description,
    category_names, choose_model_under, inherit_fast_tier,
};
use crate::progress::{ProgressSink, wait_with_progress};
use crate::record::{StateDir, TaskRecord, default_state_root, now_ms, sweep_expired};
use crate::render::{CATEGORY_UNAVAILABLE_TYPE, TASK_NOTE_TYPE};
use crate::runner::{CancelToken, TaskRunner};
use crate::settings::{Lineage, TASK_ID_ENV, TaskSettings, can_spawn_at_depth};
use crate::skills::{DirSkillResolver, skill_block, skill_roots};
use crate::summary::{status_line, task_row};
use crate::usage_hint::{USAGE_HINT_FLAG, usage_message};
use crate::warnings::{first_warning, warning_details, warning_text};
use maho_config::allowed_providers::stricter_allowed_providers;
use maho_ext_api::{
    BeforeAgentStartEventResult, ChildPermissions, CustomMessage, DeliverAs, EvalHandleKind,
    EventKind, EventResult, Extension, ExtensionApi, ExtensionContext, ExtensionEvent,
    ExtensionRuntime, ExtensionUi, FlagType, FlagValue, MessageDeliveryReceipt, NotificationType,
    SendMessageOptions, ServiceTier, SharedEvalHandleHost, ToolCall, ToolContent, ToolDefinition,
    ToolError, ToolResult,
};
use maho_lsp::hooks::HookChain;
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// Tools this extension registers.
pub const TOOL_NAMES: &[&str] = &[
    "task",
    "task_output",
    "task_list",
    "task_resume",
    "task_cancel",
    "task_send",
];
/// The command that cancels a task interactively (task-control.md §3).
pub const KILL_COMMAND: &str = "task-kill";
/// How long a cancelled tool call keeps its handler running so it can stop what it started.
const CANCEL_GRACE: Duration = Duration::from_secs(10);
/// `custom_type` of a delivered background result.
pub const RESULT_MESSAGE_TYPE: &str = "task-result";
/// Key of the manager change listener that republishes the subagent spend.
const SPEND_LISTENER: &str = "subagent-spend";
/// Key prefix of the manager change listeners that publish `omo.task.updated` (one per session).
const UPDATED_LISTENER: &str = "task-updated";
/// Boolean CLI flag switching the delegation tools (`--no-omo-task`; task-integration.md §15).
pub const TASK_FLAG: &str = "omo-task";
/// Wake sources answered with an idle state while the tools are switched off (§3, §15).
const WAKE_SOURCES: &[&str] = &["senpi-task", "omo-dag"];

pub type ModelLister = Arc<dyn Fn() -> Vec<String> + Send + Sync>;

/// Host-provided pieces of the delegation extension.
#[derive(Clone)]
pub struct TaskExtension {
    /// mhc's agent dir: user agents in `<dir>/agents`, task state in `<dir>/tasks`.
    pub agent_dir: Option<PathBuf>,
    pub runner: Arc<dyn TaskRunner>,
    /// `provider/id` of the models with usable credentials, as they are when it is called. The
    /// delegation tools call it lazily and keep what it returned, except while
    /// `task.allowedProviders` holds launches to a list: then it is called again at each launch and
    /// run (more than once for one `task` launch), so a login made since the session started puts
    /// its models in a child's scope. A call runs on the calling thread, so a host that reads the
    /// credentials anew answers from memory while they are unchanged (mhc: `cli/delegation.rs`).
    pub available_models: ModelLister,
    pub isolation: Option<Arc<dyn WorkspaceIsolation>>,
    pub observers: Vec<Arc<dyn TaskObserver>>,
    pub hooks: HookChain,
    /// Tools and commands layered on the task machinery (e.g. team tools), registered with the
    /// task tools under the same depth gate.
    pub addons: Vec<Arc<dyn TaskAddon>>,
}

/// Sends a displayed follow-up message (`custom_type`, text, details) to the session that owns
/// the tools; the message triggers a turn.
/// One notification to the owning session.
///
/// The result is the host's answer, and it is not optional on purpose: a caller that cannot see a
/// refusal will mark its notice as sent and never try again, which is how a "sent" notification
/// ends up in no transcript at all. Callers log a failure (or keep it queued) rather than discard it.
pub type Notifier = Arc<dyn Fn(&str, &str, Value) -> Result<(), String> + Send + Sync>;

/// Per-call access to the delegation machinery for tools layered on top of it.
#[derive(Clone)]
pub struct TaskScope {
    shared: Arc<Shared>,
    info: Arc<CallInfo>,
}

impl TaskScope {
    /// The task manager of the calling session (same state directory as `task`).
    pub fn manager(&self) -> Arc<TaskManager> {
        self.shared.manager(&self.info.session_id)
    }
    pub fn session_id(&self) -> &str {
        &self.info.session_id
    }
    /// The calling session as seen by the task controls.
    pub fn caller(&self) -> Caller {
        caller(&self.shared, &self.info)
    }
    /// A scope outside a live session (embedding, tests): `session_id` calls from `cwd` with the
    /// configuration `view`. Background results are not delivered anywhere, and the project is
    /// untrusted until [`TaskScope::set_project_trusted`] says otherwise.
    pub fn detached(config: TaskExtension, cwd: PathBuf, session_id: &str, view: Value) -> Self {
        Self::detached_in(config, cwd, session_id, view, Lineage::current())
    }
    /// [`TaskScope::detached`] for a process at `lineage` (depth and root session) instead of
    /// the one read from this process's environment.
    pub fn detached_in(
        config: TaskExtension,
        cwd: PathBuf,
        session_id: &str,
        view: Value,
        lineage: Lineage,
    ) -> Self {
        let settings = TaskSettings::from_view(Some(&view));
        let agents = |project_trusted| {
            discover(
                &cwd,
                config.agent_dir.as_deref(),
                view.get("agents"),
                project_trusted,
            )
        };
        let (discovery, without_project) = (agents(true), agents(false));
        let steer = steer_channel(config.agent_dir.as_deref(), &view);
        let shared = Arc::new(Shared {
            config,
            cwd: cwd.clone(),
            view,
            settings,
            live_allowed_providers: Arc::new(|| None),
            discovery,
            without_project,
            project_trusted: std::sync::atomic::AtomicBool::new(false),
            lineage,
            available: OnceLock::new(),
            sender: None,
            steer,
            spend: Arc::default(),
            runtime: None,
        });
        Self {
            shared,
            info: Arc::new(CallInfo::plain(cwd, session_id)),
        }
    }
    /// The calling session's model (`provider/id`), when known.
    pub fn parent_model(&self) -> Option<&str> {
        self.info.parent_model.as_deref()
    }
    /// This scope as seen from `session_id` (same configuration, cwd and model).
    #[must_use]
    pub fn for_session(&self, session_id: &str) -> Self {
        let mut info = (*self.info).clone();
        session_id.clone_into(&mut info.session_id);
        Self {
            shared: Arc::clone(&self.shared),
            info: Arc::new(info),
        }
    }
    pub(crate) fn addons(&self) -> &[Arc<dyn TaskAddon>] {
        &self.shared.config.addons
    }
    /// The eval handle host of this configuration (delegation-defaults.md §2.3): serves agent
    /// handles from the calling session's task manager and forwards other kinds to the addon
    /// that claims them.
    pub fn eval_handle_host(&self) -> SharedEvalHandleHost {
        Arc::new(crate::eval_handles::TaskEvalHandles::new(self.clone()))
    }
    /// This scope with `model` as the calling session's model: requests built from it use
    /// `model` as the last model candidate (workflow-dag.md Delta D1). `None` keeps the current
    /// one.
    #[must_use]
    pub fn with_parent_model(&self, model: Option<String>) -> Self {
        let Some(model) = model.filter(|model| !model.trim().is_empty()) else {
            return self.clone();
        };
        let mut info = (*self.info).clone();
        info.parent_model = Some(model);
        Self {
            shared: Arc::clone(&self.shared),
            info: Arc::new(info),
        }
    }
    /// `task_send` (task-control.md §1) from this scope.
    pub async fn send(&self, params: Value) -> Result<ToolResult, ToolError> {
        run_send_tool(Arc::clone(&self.shared), params, (*self.info).clone()).await
    }
    pub fn cwd(&self) -> &Path {
        &self.info.cwd
    }
    /// Whether the calling session's project is trusted. Only then do the project's own agents and
    /// skills apply to the tasks this scope starts.
    pub fn project_trusted(&self) -> bool {
        self.shared.project_trusted()
    }
    /// Records the trust of a scope that no session context reaches (embedding, tests; untrusted
    /// until set). A live session's tool calls, commands and events record it themselves.
    pub fn set_project_trusted(&self, trusted: bool) {
        self.shared
            .project_trusted
            .store(trusted, std::sync::atomic::Ordering::Relaxed);
    }
    /// The merged configuration view.
    pub fn view(&self) -> &Value {
        &self.shared.view
    }
    pub fn settings(&self) -> &TaskSettings {
        &self.shared.settings
    }
    /// A background spawn request from a `task`-shaped item (`task`, `agent`, `category`,
    /// `model`, `name`, `isolated`), with the `task` tool's agent and model rules.
    ///
    /// # Errors
    /// Missing task, unknown agent, or no usable model.
    pub fn request(&self, item: &Value, context: Option<&str>) -> Result<SpawnRequest, String> {
        let (mut request, notes) =
            spawn_request(&self.shared, item, context, Some(true), &self.info)?;
        for note in notes {
            report_note(&self.shared, &self.info, &note);
        }
        request.background = true;
        Ok(request)
    }
    /// The session's message sender, when it has one. Notices go out as steers (task-integration.md
    /// §4): a lead that is mid-turn reads them at its next tool boundary.
    pub fn notifier(&self) -> Option<Notifier> {
        self.notifier_as(DeliverAs::Steer)
    }

    /// [`TaskScope::notifier`] with an explicit delivery mode (workflow notices stay follow-ups).
    /// While the session is held the notice is accepted and sent when the hold ends
    /// (task-integration.md §6): a notice triggers a turn the user did not ask for.
    pub fn notifier_as(&self, deliver_as: DeliverAs) -> Option<Notifier> {
        let sender = self.shared.sender.clone()?;
        let manager = self.shared.manager(&self.info.session_id);
        Some(Arc::new(
            move |custom_type: &str, text: &str, details: Value| {
                let message = CustomMessage {
                    custom_type: custom_type.to_owned(),
                    content: vec![ToolContent::text(text)],
                    display: true,
                    details: Some(details),
                };
                let options = SendMessageOptions {
                    trigger_turn: true,
                    deliver_as: Some(deliver_as),
                };
                let sender = Arc::clone(&sender);
                manager.send_unless_held(Box::new(move || {
                    sender
                        .send_message(message, options)
                        .map_err(|error| error.to_string())
                }))
            },
        ))
    }
}

/// A change of the owning session's hold (task-integration.md §6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoldChange {
    /// The user stopped the session: make no progress they did not ask for.
    Paused,
    /// The hold ended (a resume at least as new as the pause): continue.
    Released,
}

/// Handler of an addon tool.
pub type AddonHandler = Arc<
    dyn Fn(
            TaskScope,
            Value,
            CancelToken,
        ) -> crate::runner::BoxFuture<'static, Result<ToolResult, ToolError>>
        + Send
        + Sync,
>;

/// A tool contributed by a [`TaskAddon`].
#[derive(Clone)]
pub struct AddonTool {
    pub name: String,
    pub label: String,
    pub description: String,
    pub parameters: Value,
    pub handler: AddonHandler,
}

/// A slash command contributed by a [`TaskAddon`]; the handler's text is shown to the user.
#[derive(Clone)]
pub struct AddonCommand {
    pub name: String,
    pub description: String,
    pub handler: Arc<dyn Fn(TaskScope, String) -> String + Send + Sync>,
}

/// Emits one RPC event (`name`, payload) to the clients of the session.
pub type RpcEmitter = crate::rpc::Emitter;

/// Handler of an addon RPC method: the scope of the attached session (`None` before a session
/// started), the request payload and the event emitter; the answer is the response payload.
pub type AddonRpcHandler = Arc<
    dyn Fn(Option<TaskScope>, Value, RpcEmitter) -> crate::runner::BoxFuture<'static, Value>
        + Send
        + Sync,
>;

/// An extension RPC method contributed by a [`TaskAddon`] (registered with the task tools).
#[derive(Clone)]
pub struct AddonRpcMethod {
    pub name: String,
    pub handler: AddonRpcHandler,
}

/// Tools and commands built on the task machinery.
pub trait TaskAddon: Send + Sync {
    fn tools(&self) -> Vec<AddonTool>;
    fn commands(&self) -> Vec<AddonCommand> {
        Vec::new()
    }
    /// RPC methods answered for external clients (e.g. `omo.dag.*`).
    fn rpc_methods(&self) -> Vec<AddonRpcMethod> {
        Vec::new()
    }
    /// Handles a `task_send` to `<group>/<member>` (or `<group>/*`); `None` = not this addon's.
    fn route_message(
        &self,
        _scope: &TaskScope,
        _group: &str,
        _member: &str,
        _message: &str,
    ) -> Option<Result<ToolResult, String>> {
        None
    }
    /// Session-level registration (event handlers, status, wake sources) next to the task tools.
    /// `scope` carries the extension's configuration; [`TaskScope::for_session`] addresses one
    /// session.
    fn register(&self, _api: &mut ExtensionApi, _scope: &TaskScope) {}
    /// The owning session was held or released; the task manager already holds its own queue and
    /// results.
    fn session_hold(&self, _scope: &TaskScope, _change: HoldChange) {}
    /// Claims eval handles of `kind` (`agent(...)`-style handles of this addon's work, e.g.
    /// workpools): the host serving them for `scope`'s session. `None` = not this addon's kind.
    fn eval_handles(
        &self,
        _kind: EvalHandleKind,
        _scope: &TaskScope,
    ) -> Option<SharedEvalHandleHost> {
        None
    }
}

static MANAGERS: Mutex<Option<HashMap<PathBuf, Arc<TaskManager>>>> = Mutex::new(None);

/// The background tasks of every task manager of this process, offered to other extensions
/// (`thread_interrupt` stops the tasks of the turn it aborts).
struct TaskBackgroundJobs;

impl TaskBackgroundJobs {
    fn managers() -> Vec<Arc<TaskManager>> {
        lock(&MANAGERS)
            .as_ref()
            .map(|managers| managers.values().cloned().collect())
            .unwrap_or_default()
    }
}

impl maho_ext_api::BackgroundJobs for TaskBackgroundJobs {
    fn running(&self, session_id: &str, since_ms: u64) -> Vec<maho_ext_api::BackgroundJob> {
        Self::managers()
            .iter()
            .flat_map(|manager| manager.background_jobs_of(session_id, since_ms))
            .map(|record| maho_ext_api::BackgroundJob {
                id: record.id,
                description: record.description,
                started_at_ms: record.started_at_ms,
            })
            .collect()
    }

    fn stop(&self, session_id: &str, job_id: &str) -> bool {
        Self::managers()
            .iter()
            .any(|manager| manager.stop_background_job(session_id, job_id))
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct Shared {
    config: TaskExtension,
    cwd: PathBuf,
    view: Value,
    settings: TaskSettings,
    /// What a fresh read of the configuration yields for `task.allowedProviders` now; a scope
    /// outside a live session (embedding, tests) reads none.
    live_allowed_providers: AllowedProvidersSource,
    /// The agents of a trusted project: its own `.omo/agents`, the user's and the bundled ones.
    discovery: Discovery,
    /// The agents of an untrusted project: the user's and the bundled ones only.
    without_project: Discovery,
    /// Whether the host trusts the session's project, as last reported by a tool call, command or
    /// event that carried the session's context; `false` until then and in a detached scope
    /// ([`TaskScope::set_project_trusted`]). Only a trusted project's own agents and skills apply
    /// to the tasks the session starts.
    project_trusted: std::sync::atomic::AtomicBool,
    /// Depth and root session of this process.
    lineage: Lineage,
    /// The available models as first read, kept while no `task.allowedProviders` list holds
    /// launches (see [`Shared::available`]).
    available: OnceLock<Vec<String>>,
    sender: Option<Arc<ExtensionApi>>,
    /// Steering channel into running children (task-control.md §1.1).
    steer: Option<Arc<dyn SteerChannel>>,
    /// Footer subagent spend of the session (task-integration.md §2.3).
    spend: Arc<SpendPublisher>,
    /// The session's runtime, for the `omo-task` switch (`None` outside a live session).
    runtime: Option<ExtensionRuntime>,
}

/// Where the subagent spend is published, bound at session start.
struct SpendTarget {
    ui: Arc<dyn ExtensionUi>,
    agent_dir: PathBuf,
    state_root: PathBuf,
    session_id: String,
}

/// Publishes the summed spend of the session's task tree to the footer, skipping repeats.
#[derive(Default)]
struct SpendPublisher {
    target: Mutex<Option<SpendTarget>>,
    last: Mutex<Option<Option<f64>>>,
}

impl SpendPublisher {
    fn bind(&self, target: SpendTarget) {
        *lock(&self.target) = Some(target);
        *lock(&self.last) = None;
    }

    fn publish(&self) {
        let Some((ui, agent_dir, state_root, session_id)) =
            lock(&self.target).as_ref().map(|target| {
                (
                    Arc::clone(&target.ui),
                    target.agent_dir.clone(),
                    target.state_root.clone(),
                    target.session_id.clone(),
                )
            })
        else {
            return;
        };
        if !ui.supports_subagent_cost() {
            return;
        }
        let total = crate::usage::subagent_spend(&agent_dir, &state_root, &session_id);
        let value = (total > 0.0).then_some(total);
        {
            let mut last = lock(&self.last);
            if *last == Some(value) {
                return;
            }
            *last = Some(value);
        }
        ui.set_subagent_cost(value);
    }
}

impl Shared {
    /// `provider/id` of the models with usable credentials. Reading them builds a model runtime, so
    /// they are read once and kept, except while `task.allowedProviders` holds this session's
    /// launches to a list: that list scopes every child to the listed models available to the
    /// session, so each read asks the host again and a login made since the session started puts
    /// its models in scope. The manager reads them the same way, at each launch and run.
    fn available(&self) -> Vec<String> {
        if self.allowed_providers().is_some() {
            return (self.config.available_models)();
        }
        self.available
            .get_or_init(|| (self.config.available_models)())
            .clone()
    }

    /// The `task.allowedProviders` this session holds launches to: the list it started with, held to
    /// the one a fresh read of the configuration yields now (omo #16403). A hot reload that rejects
    /// what was saved keeps the running runtime, and a malformed list reads as an empty one (which
    /// allows no provider), so reading it at each launch keeps the session from being less
    /// restricted than a fresh load of the same files.
    fn allowed_providers(&self) -> Option<Vec<String>> {
        held_to_live_list(
            self.settings.allowed_providers.as_deref(),
            &self.live_allowed_providers,
        )
    }

    /// Whether `--no-omo-task` switched the tools off for this session.
    fn switched_off(&self) -> bool {
        self.runtime.as_ref().is_some_and(switched_off)
    }

    /// Records the project trust the host reports on `ctx`, a context of this session.
    fn observe_trust(&self, ctx: &ExtensionContext) {
        self.project_trusted.store(
            ctx.is_project_trusted(),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    fn project_trusted(&self) -> bool {
        self.project_trusted
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The agents this session may start: a project's own only once it is trusted.
    fn agents(&self) -> &Discovery {
        if self.project_trusted() {
            &self.discovery
        } else {
            &self.without_project
        }
    }

    /// The names of every tool this extension registers (addon tools included).
    fn tool_names(&self) -> Vec<String> {
        TOOL_NAMES
            .iter()
            .map(|name| (*name).to_owned())
            .chain(
                self.config
                    .addons
                    .iter()
                    .flat_map(|addon| addon.tools())
                    .map(|tool| tool.name),
            )
            .collect()
    }

    fn state_root(&self, session_id: &str) -> PathBuf {
        if let Some(dir) = &self.settings.state_dir {
            return if dir.is_absolute() {
                dir.clone()
            } else {
                self.cwd.join(dir)
            };
        }
        default_state_root(&self.agent_base(), session_id)
    }

    /// The directory whose `tasks/` holds the default state directories.
    fn agent_base(&self) -> PathBuf {
        self.config
            .agent_dir
            .clone()
            .unwrap_or_else(|| self.cwd.join(".omo"))
    }

    /// Every state directory tasks of this agent dir may live in (the configured one included).
    fn all_state_dirs(&self) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = std::fs::read_dir(self.agent_base().join("tasks"))
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect();
        if self.settings.state_dir.is_some() {
            let configured = self.state_root("");
            if !dirs.contains(&configured) {
                dirs.push(configured);
            }
        }
        dirs
    }

    fn manager(&self, session_id: &str) -> Arc<TaskManager> {
        let root = self.state_root(session_id);
        let manager = {
            let mut managers = lock(&MANAGERS);
            let managers = managers.get_or_insert_with(HashMap::new);
            Arc::clone(managers.entry(root.clone()).or_insert_with(|| {
                TaskManager::new(TaskManagerOptions {
                    state: StateDir::new(root),
                    settings: self.settings.clone(),
                    runner: Arc::clone(&self.config.runner),
                    isolation: self.config.isolation.clone(),
                    observers: self.config.observers.clone(),
                    hooks: self.config.hooks.clone(),
                    depth: self.lineage.depth,
                })
            }))
        };
        manager.set_steer_channel(self.steer.clone());
        manager.set_single_run_agents(self.agents().non_resumable());
        // An instance whose runtime a reload retired (the process-wide workflow scheduler still
        // holds it) leaves the live session's permission source, update emitter, settled batcher
        // and change listeners alone: its sender could only fail as stale.
        let active = self.runtime.as_ref().map(ExtensionRuntime::assert_active);
        if matches!(active, Some(Err(_))) {
            return manager;
        }
        if let Some(source) = self.runtime.clone().and_then(permission_source) {
            manager.set_permission_source(session_id, source);
        }
        let (kept, live) = (
            self.settings.allowed_providers.clone(),
            Arc::clone(&self.live_allowed_providers),
        );
        manager.set_allowed_providers_source(
            session_id,
            Arc::new(move || held_to_live_list(kept.as_deref(), &live)),
        );
        // Read at each launch and run under a list, so a login made mid-session counts.
        manager.set_available_models_source(session_id, Arc::clone(&self.config.available_models));
        if let Some(sender) = &self.sender {
            let events = Arc::clone(sender);
            crate::rpc::bind_updates(
                &manager.state().root,
                Arc::new(move |name, payload| {
                    if let Err(error) = events.rpc_emit(name, payload) {
                        maho_ext_api::diagnostic(&format!("task: {name}: {}", error.message));
                    }
                }),
            );
            crate::transport::bind_settled_batcher(
                &manager,
                Arc::clone(sender),
                self.settings.completion_transport_limit,
                self.settings.completion_batch_limit,
            );
            let notices = Arc::clone(sender);
            manager.set_on_stalled(Arc::new(move |record: &TaskRecord, text: &str| {
                notices
                    .send_message_with_receipt(
                        CustomMessage {
                            custom_type: TASK_NOTE_TYPE.to_owned(),
                            content: vec![ToolContent::text(text)],
                            display: true,
                            details: Some(json!({"event": "stalled", "id": record.id})),
                        },
                        SendMessageOptions {
                            trigger_turn: true,
                            deliver_as: Some(DeliverAs::Steer),
                        },
                    )
                    .unwrap_or_else(|error| MessageDeliveryReceipt::failed(error.to_string()))
            }));
            let spend = Arc::clone(&self.spend);
            manager.set_change_listener(SPEND_LISTENER, Some(coalesced(move || spend.publish())));
            let (state, session) = (manager.state().clone(), session_id.to_owned());
            manager.set_change_listener(
                &format!("{UPDATED_LISTENER}:{session_id}"),
                Some(coalesced(move || {
                    crate::rpc::publish_updates(&state, &session);
                })),
            );
        }
        manager
    }
}

/// A record listener that runs `work` (a read of every record) off the writing thread, which may be
/// a runtime worker or a delivery callback. Writes that arrive while a run is waiting are folded
/// into it and runs never overlap, so the last run always reads the latest records. Without a
/// runtime the work runs in place.
fn coalesced(work: impl Fn() + Send + Sync + 'static) -> crate::manager::RecordListener {
    let work = Arc::new(work);
    let scheduled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let running = Arc::new(Mutex::new(()));
    Arc::new(move |_record: &TaskRecord| {
        if scheduled.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let (work, scheduled, running) = (
            Arc::clone(&work),
            Arc::clone(&scheduled),
            Arc::clone(&running),
        );
        let run = move || {
            let _running = lock(&running);
            scheduled.store(false, std::sync::atomic::Ordering::SeqCst);
            work();
        };
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => drop(handle.spawn_blocking(run)),
            Err(_) => run(),
        }
    })
}

fn text_result(text: String, details: Value) -> ToolResult {
    ToolResult {
        content: vec![ToolContent::text(text)],
        details: Some(details),
        structured_content: None,
        is_error: None,
    }
}

fn str_param<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn bool_param(params: &Value, key: &str) -> Option<bool> {
    params.get(key).and_then(Value::as_bool)
}

/// Older argument names of `task` (canonical, alias); accepted, never advertised in the schema
/// (delegation-defaults.md §3.2).
const TASK_ALIASES: &[(&str, &str)] = &[
    ("task", "prompt"),
    ("agent", "subagent_type"),
    ("background", "run_in_background"),
];
/// Older argument names of `task_output` (§3.3).
const OUTPUT_ALIASES: &[(&str, &str)] = &[("id", "task_id")];
/// Top-level `task` arguments a `tasks[]` item inherits when it does not set them.
const INHERITED: &[&str] = &["agent", "category", "model", "load_skills"];

/// `params` with every alias renamed to its canonical argument.
///
/// # Errors
/// An alias and its canonical argument given with different values.
fn canonical_args(params: &Value, aliases: &[(&str, &str)]) -> Result<Value, String> {
    let Some(object) = params.as_object() else {
        return Ok(params.clone());
    };
    for (canonical, alias) in aliases {
        if let (Some(old), Some(new)) = (object.get(*alias), object.get(*canonical))
            && old != new
        {
            return Err(format!(
                "Conflicting arguments `{canonical}` and `{alias}` (`{alias}` is the older name of `{canonical}`): pass only one of them"
            ));
        }
    }
    let mut out = serde_json::Map::new();
    for (key, value) in object {
        match aliases.iter().find(|(_, alias)| *alias == key.as_str()) {
            Some((canonical, _)) => {
                if !object.contains_key(*canonical) {
                    out.insert((*canonical).to_owned(), value.clone());
                }
            }
            None => {
                out.insert(key.clone(), value.clone());
            }
        }
    }
    Ok(Value::Object(out))
}

/// A `tasks[]` item in canonical form with the top-level defaults it does not set itself.
fn batch_item(item: &Value, top: &Value) -> Result<Value, String> {
    let mut item = canonical_args(item, TASK_ALIASES)?;
    if let Some(object) = item.as_object_mut() {
        for key in INHERITED {
            if !object.contains_key(*key)
                && let Some(value) = top.get(*key)
            {
                object.insert((*key).to_owned(), value.clone());
            }
        }
    }
    Ok(item)
}

#[derive(Clone)]
struct CallInfo {
    /// The tool call, when the session records its result: `None` for a call made from an eval cell,
    /// whose code has the result once it returns.
    call: Option<ResultCall>,
    cwd: PathBuf,
    session_id: String,
    parent_model: Option<String>,
    /// The tool call's partial-result callback (live progress, task-integration.md §7.3).
    on_update: Option<ProgressSink>,
    /// The prompt-cache-safe foreground wait budget in seconds (`None` = unbounded;
    /// task-integration.md §8).
    wait_budget: Option<f64>,
    /// The credentialed catalog when the calling session runs on the priority service tier
    /// (task-integration.md §10); `None` otherwise.
    fast_catalog: Option<Arc<Vec<CatalogModel>>>,
    /// The calling session's UI, for warnings.
    ui: Option<Arc<dyn ExtensionUi>>,
}

impl CallInfo {
    fn plain(cwd: PathBuf, session_id: &str) -> Self {
        Self {
            call: None,
            cwd,
            session_id: session_id.to_owned(),
            parent_model: None,
            on_update: None,
            wait_budget: None,
            fast_catalog: None,
            ui: None,
        }
    }
}

fn catalog_entry(model: &maho_ext_api::Model) -> CatalogModel {
    CatalogModel {
        reference: format!("{}/{}", model.provider, model.id),
        priority: matches!(
            model.service_tier,
            Some(maho_ai::types::ServiceTierPreference::Priority)
        ),
        upstream_id: model.upstream_model_id.clone(),
    }
}

/// The credentialed catalog when `ctx`'s session runs on the priority tier ("fast mode").
fn fast_catalog(ctx: &ExtensionContext) -> Option<Arc<Vec<CatalogModel>>> {
    let tier = ctx.current_effective_service_tier().ok().flatten();
    (tier == Some(ServiceTier::Priority)).then(|| {
        Arc::new(
            ctx.model_registry
                .get_available()
                .iter()
                .map(catalog_entry)
                .collect(),
        )
    })
}

/// Which of the tool calls `calls` have a successful result in `session`.
fn recorded_calls(session: &dyn maho_ext_api::SessionManager, calls: &[&str]) -> BTreeSet<String> {
    let mut recorded = BTreeSet::new();
    session.for_each_entry_rev_where(
        &|entry| {
            let message = &entry["message"];
            message["role"] == "toolResult"
                && message["toolCallId"].as_str().is_some_and(|call| {
                    calls.contains(&call) || call.starts_with(maho_ext_api::RESIDENT_STRING_PREFIX)
                })
        },
        &mut |entry| {
            let message = &entry.data["message"];
            if message["isError"] != true
                && let Some(call) = message["toolCallId"].as_str()
                && calls.contains(&call)
            {
                recorded.insert(call.to_owned());
            }
            if calls.iter().all(|call| recorded.contains(*call)) {
                std::ops::ControlFlow::Break(())
            } else {
                std::ops::ControlFlow::Continue(())
            }
        },
    );
    recorded
}

fn call_info(call: &ToolCall<'_>, shared: &Shared) -> CallInfo {
    match call.context {
        Some(context) => {
            let host = context
                .as_any()
                .and_then(|any| any.downcast_ref::<ExtensionContext>());
            if let Some(host) = host {
                shared.observe_trust(host);
            }
            CallInfo {
                // The host names nested calls `<outer call>/<number>`.
                call: (!call.id.contains('/')).then(|| ResultCall {
                    session: context.session_manager().session_id().to_owned(),
                    id: call.id.to_owned(),
                }),
                cwd: context.cwd().to_path_buf(),
                session_id: context.session_manager().session_id().to_owned(),
                parent_model: context
                    .model()
                    .map(|model| format!("{}/{}", model.provider, model.id)),
                on_update: call.on_update.clone(),
                wait_budget: context.get_prompt_cache_safe_wait_seconds(),
                fast_catalog: host.and_then(fast_catalog),
                ui: host.map(|ctx| Arc::clone(&ctx.ui)),
            }
        }
        None => CallInfo {
            on_update: call.on_update.clone(),
            ..CallInfo::plain(shared.cwd.clone(), "default")
        },
    }
}

/// A list-of-strings parameter; `Err` when present but not an array of strings.
fn string_list_param(params: &Value, key: &str) -> Result<Option<Vec<String>>, String> {
    let Some(value) = params.get(key).filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let items = value
        .as_array()
        .ok_or_else(|| format!("`{key}` must be an array of strings"))?;
    items
        .iter()
        .map(|item| {
            item.as_str()
                .map(|text| text.trim().to_owned())
                .ok_or_else(|| format!("`{key}` must be an array of strings"))
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

/// The `load_skills` block for `names` and one note per skill that was not found.
fn load_skills(shared: &Shared, cwd: &Path, names: &[String]) -> (String, Vec<String>) {
    let extra: Vec<PathBuf> = shared
        .config
        .agent_dir
        .iter()
        .map(|dir| dir.join("skills"))
        .collect();
    let roots = skill_roots(
        cwd,
        shared.project_trusted(),
        &extra,
        &maho_skills::RootResolver::default(),
        &maho_skills::NoticeContext::diagnostic(),
    );
    let (prefix, missing) = skill_block(&DirSkillResolver { roots }, names);
    let notes = missing
        .into_iter()
        .map(|name| format!("Warning: skill \"{name}\" was not found; the task runs without it."))
        .collect();
    (prefix, notes)
}

/// The tool allowlist for a task: the requested tools the agent allows.
fn tool_allowlist(
    agent: &crate::agents::AgentDefinition,
    requested: Option<Vec<String>>,
) -> Result<Option<Vec<String>>, String> {
    let Some(requested) = requested else {
        return Ok(None);
    };
    let mut tools: Vec<String> = Vec::new();
    for tool in requested.into_iter().filter(|tool| !tool.is_empty()) {
        if !tools.contains(&tool) {
            tools.push(tool);
        }
    }
    if tools.is_empty() {
        return Err("`tools` must name at least one tool".to_owned());
    }
    if let Some(allowed) = &agent.tools {
        tools.retain(|tool| allowed.contains(tool));
        if tools.is_empty() {
            return Err(format!(
                "None of the requested tools is available to agent \"{}\" (it allows: {})",
                agent.name,
                allowed.join(", ")
            ));
        }
    }
    Ok(Some(tools))
}

/// Shows a warning about a task started for a feature (a workflow node, a team member, a pool
/// worker) whose tool result does not carry it: a UI warning and a displayed message that does not
/// start a turn, so the user and the model both see it. Once per session and text, since features
/// build the same request again (retries, previews).
fn report_note(shared: &Shared, info: &CallInfo, note: &str) {
    maho_ext_api::diagnostic(&format!("task: {note}"));
    if !first_warning(&info.session_id, &format!("note:{note}")) {
        return;
    }
    if let Some(ui) = &info.ui {
        ui.notify(note, NotificationType::Warning);
    }
    if let Some(sender) = &shared.sender
        && let Err(error) = sender.send_message(
            CustomMessage {
                custom_type: TASK_NOTE_TYPE.to_owned(),
                content: vec![ToolContent::text(note)],
                display: true,
                details: None,
            },
            SendMessageOptions {
                trigger_turn: false,
                deliver_as: None,
            },
        )
    {
        maho_ext_api::diagnostic(&format!("task: {error}"));
    }
}

/// Tells the user once per session and category that a category fell back (§13).
fn warn_unavailable_category(shared: &Shared, info: &CallInfo, report: &CategoryUnavailable) {
    if !shared
        .settings
        .warns_for_category(Some(&shared.view), &report.category)
        || !first_warning(&info.session_id, &report.category)
    {
        return;
    }
    let text = warning_text(report);
    if let Some(ui) = &info.ui {
        ui.notify(&text, NotificationType::Warning);
    }
    if let Some(sender) = &shared.sender
        && let Err(error) = sender.send_message(
            CustomMessage {
                custom_type: CATEGORY_UNAVAILABLE_TYPE.to_owned(),
                content: vec![ToolContent::text(&text)],
                display: true,
                details: Some(warning_details(report)),
            },
            SendMessageOptions {
                trigger_turn: false,
                deliver_as: None,
            },
        )
    {
        maho_ext_api::diagnostic(&format!("task: {error}"));
    }
}

/// The spawn request of one `task` item and the warning lines for the tool result.
fn spawn_request(
    shared: &Shared,
    item: &Value,
    context: Option<&str>,
    background: Option<bool>,
    info: &CallInfo,
) -> Result<(SpawnRequest, Vec<String>), String> {
    let item = &canonical_args(item, TASK_ALIASES)?;
    let task = str_param(item, "task").ok_or("Missing required parameter: task")?;
    let agent_name = str_param(item, "agent").unwrap_or(DEFAULT_AGENT);
    let agents = shared.agents();
    let Some(agent) = agents.get(agent_name) else {
        return Err(format!(
            "Unknown agent \"{agent_name}\". Available agents: {}",
            agents.names().join(", ")
        ));
    };
    if agent.name == PLAN_REVIEWER {
        plan_target(task, &info.cwd)?;
    }
    let merge = match item.get("merge").filter(|value| !value.is_null()) {
        None => None,
        Some(Value::String(mode)) if mode == "patch" || mode == "branch" => Some(mode.clone()),
        Some(other) => {
            return Err(format!(
                "Invalid merge mode {other}: use \"patch\" or \"branch\""
            ));
        }
    };
    let apply = match item.get("apply").filter(|value| !value.is_null()) {
        None => None,
        Some(Value::Bool(apply)) => Some(*apply),
        Some(_) => return Err("`apply` must be a boolean".to_owned()),
    };
    let tools = tool_allowlist(agent, string_list_param(item, "tools")?)?;
    let skills = string_list_param(item, "load_skills")?.unwrap_or_default();
    let isolated = bool_param(item, "isolated").unwrap_or(shared.settings.isolation_enabled);
    let mut notes = Vec::new();
    let isolation = if isolated {
        IsolationOverrides { apply, merge }
    } else {
        if apply.is_some() || merge.is_some() {
            notes.push(
                "Warning: `apply`/`merge` only affect isolated tasks; this task is not isolated, so they were ignored."
                    .to_owned(),
            );
        }
        IsolationOverrides::default()
    };
    let available = shared.available();
    let mut choice = choose_model_under(
        agent,
        &ModelRequest {
            explicit_model: str_param(item, "model"),
            category: str_param(item, "category"),
        },
        &ModelContext {
            view: Some(&shared.view),
            available: &available,
            parent_model: info.parent_model.as_deref(),
        },
        shared.allowed_providers(),
    )?;
    if let Some(catalog) = &info.fast_catalog {
        inherit_fast_tier(&mut choice, catalog);
    }
    if let Some(report) = &choice.unavailable {
        warn_unavailable_category(shared, info, report);
    }
    let (skill_prefix, skill_notes) = if skills.is_empty() {
        (String::new(), Vec::new())
    } else {
        load_skills(shared, &info.cwd, &skills)
    };
    notes.extend(skill_notes);
    let request = SpawnRequest {
        agent: agent.clone(),
        task: task.to_owned(),
        context: context.map(str::to_owned),
        name: str_param(item, "name").map(str::to_owned),
        choice,
        cwd: info.cwd.clone(),
        background: bool_param(item, "background")
            .or(background)
            .unwrap_or(agent.background),
        isolated,
        group: None,
        pane: bool_param(item, "pane"),
        quiet: false,
        owner_session: Some(info.session_id.clone()),
        root_session: Some(shared.lineage.root_of(&info.session_id)),
        owner_kind: None,
        options: TaskOptions {
            description: str_param(item, "description").map(str::to_owned),
            task_summary: str_param(item, "task_summary").map(str::to_owned),
            tools,
            skill_prefix,
            isolation,
            env: std::collections::BTreeMap::new(),
            session_id: None,
        },
    };
    Ok((request, notes))
}

/// The gateway steering channel of `<agent dir>/gateway` (or `$MAHO_GATEWAY_DIR`).
fn steer_channel(agent_dir: Option<&Path>, view: &Value) -> Option<Arc<dyn SteerChannel>> {
    let agent_dir = agent_dir?;
    let env = |key: &str| std::env::var(key).ok();
    Some(Arc::new(GatewaySteer {
        store: maho_gateway::Store::new(maho_gateway::default_root(agent_dir, &env)),
        enabled: maho_gateway::Settings::from_view(Some(view), &env).enabled,
    }))
}

fn caller(shared: &Shared, info: &CallInfo) -> Caller {
    Caller {
        session_id: info.session_id.clone(),
        root_session: shared.lineage.root_of(&info.session_id),
    }
}

fn outcome_result(outcome: control::Outcome) -> ToolResult {
    let is_error = outcome.is_error().then_some(true);
    ToolResult {
        content: vec![ToolContent::text(outcome.text)],
        details: Some(outcome.details),
        structured_content: None,
        is_error,
    }
}

async fn run_send_tool(
    shared: Arc<Shared>,
    params: Value,
    info: CallInfo,
) -> Result<ToolResult, ToolError> {
    let to = str_param(&params, "to").unwrap_or_default().to_owned();
    let message = params
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if to.is_empty() {
        return Ok(outcome_result(control::Outcome {
            kind: "invalid_arguments",
            text: "Missing required parameter: to".into(),
            details: json!({"kind": "invalid_arguments"}),
        }));
    }
    let all_sessions = bool_param(&params, "all_sessions").unwrap_or(false);
    if let Some((group, member)) = control::split_team_target(&to) {
        if let Err(outcome) = control::check_message(&message) {
            return Ok(outcome_result(outcome));
        }
        let scope = TaskScope {
            shared: Arc::clone(&shared),
            info: Arc::new(info.clone()),
        };
        for addon in &shared.config.addons {
            if let Some(result) = addon.route_message(&scope, group, member, &message) {
                return result.map_err(ToolError::Message);
            }
        }
    }
    let manager = shared.manager(&info.session_id);
    Ok(outcome_result(control::send(
        &manager,
        &caller(&shared, &info),
        &to,
        &message,
        all_sessions,
    )))
}

async fn run_task_tool(
    shared: Arc<Shared>,
    params: Value,
    info: CallInfo,
    cancel: CancelToken,
) -> Result<ToolResult, ToolError> {
    let manager = shared.manager(&info.session_id);
    let params = canonical_args(&params, TASK_ALIASES).map_err(ToolError::Message)?;
    let context = str_param(&params, "context");
    let background = bool_param(&params, "background");
    // `promote: false` (the eval `agent()` bridge): the caller blocks on the result anyway, so
    // moving the run to the background would only hand back a notice instead of the answer.
    let wait_budget = match bool_param(&params, "promote") {
        Some(false) => None,
        _ => info.wait_budget,
    };
    let items: Vec<Value> = match params.get("tasks").and_then(Value::as_array) {
        Some(items) if !items.is_empty() => items
            .iter()
            .map(|item| batch_item(item, &params))
            .collect::<Result<_, _>>()
            .map_err(ToolError::Message)?,
        _ => vec![params.clone()],
    };
    let mut requests = Vec::new();
    let mut notes = Vec::new();
    for item in &items {
        let (request, item_notes) =
            spawn_request(&shared, item, context, background, &info).map_err(ToolError::Message)?;
        requests.push(request);
        notes.extend(item_notes);
    }
    let mut started = Vec::new();
    // The foreground results this call returns itself. Any it does not return, because it is aborted
    // or a later item cannot start, reaches the parent as a message (`Reader`).
    let mut readers = Vec::new();
    for request in requests {
        match manager.start(request) {
            Ok(record) => {
                if !record.background {
                    readers.push(manager.reader(&record.id));
                }
                started.push(record);
            }
            Err(error) => return Err(ToolError::Message(partly_started(error, &started))),
        }
    }
    let mut sections = notes;
    for record in &started {
        if record.background {
            sections.push(format!(
                "Started background task {} (agent {}, model {}). Its result is delivered automatically when it finishes; task_output id=\"{}\" checks it earlier.",
                record.id,
                record.agent,
                record.model.as_deref().unwrap_or("(default)"),
                record.id
            ));
        }
    }
    let foreground: Vec<String> = readers
        .iter()
        .map(|reader| reader.id().to_owned())
        .collect();
    let promoted = wait_foreground(
        &manager,
        &foreground,
        wait_budget,
        info.on_update.as_ref(),
        &cancel,
    )
    .await?;
    for reader in readers {
        let id = reader.id();
        if promoted.iter().any(|promoted| promoted == id) {
            sections.push(promotion_notice(id, wait_budget));
        } else if let Some(text) = manager.result_text(id) {
            sections.push(text);
            reader.returned(info.call.as_ref());
        }
    }
    let ids: Vec<&str> = started.iter().map(|record| record.id.as_str()).collect();
    let tasks: Vec<Value> = started
        .iter()
        .map(|record| {
            let status = manager
                .get(&record.id)
                .map_or(record.status, |current| current.status);
            json!({"task_id": record.id, "run_epoch": record.runs, "agent": record.agent,
                "model": record.model, "background": record.background, "status": status.as_str()})
        })
        .collect();
    let mut details = json!({"ids": ids, "tasks": tasks, "promoted": promoted});
    if let [record] = started.as_slice() {
        details["task_id"] = json!(record.id);
        details["run_epoch"] = json!(record.runs);
        if !record.background
            && let Some(current) = manager.get(&record.id)
            && !current.status.is_active()
        {
            details["status"] = json!(current.status.as_str());
            // Only a completed run has a final answer; other outcomes keep the envelope text.
            if current.status == crate::record::TaskStatus::Completed {
                details["result"] = json!(manager.state().read_output(&record.id));
            }
        }
    }
    Ok(text_result(sections.join("\n\n"), details))
}

/// The `error` of a batch item that could not start, naming the items `started` before it: they run
/// on in the background.
fn partly_started(error: String, started: &[TaskRecord]) -> String {
    if started.is_empty() {
        return error;
    }
    let ids: Vec<&str> = started.iter().map(|record| record.id.as_str()).collect();
    format!(
        "{error}\nThe rest of the batch was not started. Started before that and now in the background: {}. Their results are delivered automatically when they finish.",
        ids.join(", ")
    )
}

/// The budget as a wait limit: `None` = unbounded, zero or negative = promote at once.
fn wait_limit(budget: Option<f64>) -> Option<Duration> {
    let seconds = budget?;
    if seconds.is_nan() || seconds <= 0.0 {
        return Some(Duration::ZERO);
    }
    // An infinite or unrepresentable budget does not bound the wait.
    Duration::try_from_secs_f64(seconds).ok()
}

/// Waits for the foreground runs `ids`, at most the prompt-cache-safe `budget` (seconds) in total
/// (task-integration.md §8), so the parent's prompt cache does not expire while it waits. Runs
/// still active when the budget runs out are moved to the background; their ids are returned and
/// their results are delivered when they settle. A cancelled call cancels the runs: what became of
/// them is delivered as a message, since the host drops what a cancelled call returns.
async fn wait_foreground(
    manager: &Arc<TaskManager>,
    ids: &[String],
    budget: Option<f64>,
    progress: Option<&ProgressSink>,
    cancel: &CancelToken,
) -> Result<Vec<String>, ToolError> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    // Partial results report the runs while the tool waits (task-integration.md §7.3).
    let all = wait_with_progress(manager, ids, progress);
    let finished = async {
        match wait_limit(budget) {
            Some(limit) => tokio::time::timeout(limit, all).await.is_ok(),
            None => {
                all.await;
                true
            }
        }
    };
    tokio::select! {
        biased;
        () = cancel.cancelled() => {
            for id in ids {
                manager.cancel(id);
            }
            return Err(ToolError::Aborted);
        }
        finished = finished => {
            if finished {
                return Ok(Vec::new());
            }
        }
    }
    Ok(ids
        .iter()
        .filter(|id| manager.promote(id))
        .cloned()
        .collect())
}

fn promotion_notice(id: &str, budget: Option<f64>) -> String {
    let seconds = budget.unwrap_or(0.0).max(0.0);
    format!(
        "Task {id} is still running and now continues in the background: waiting longer than {seconds} s would let this conversation's prompt cache expire. Its result is delivered to you automatically when it finishes, so keep working or end your turn; do not poll for it."
    )
}

/// `task_output` modes (interface facts).
const OUTPUT_MODES: &[&str] = &["status", "tail", "full"];
/// Size cap of a `full` transcript.
const FULL_OUTPUT_LIMIT: usize = 64 * 1024;

/// `tail_lines`: an integer (integral floats accepted), default 20, clamped to 1..=200.
fn tail_lines(params: &Value) -> usize {
    let requested = params.get("tail_lines").and_then(|value| {
        value.as_u64().or_else(|| {
            value
                .as_f64()
                .filter(|number| number.fract() == 0.0 && *number >= 0.0)
                .map(|number| number.min(1_000.0) as u64)
        })
    });
    usize::try_from(requested.unwrap_or(20).clamp(1, 200)).unwrap_or(20)
}

/// `lines` capped at `limit` bytes: the head and the tail with one elision line between them.
fn cap_lines(lines: Vec<String>, limit: usize) -> Vec<String> {
    let total: usize = lines.iter().map(|line| line.len() + 1).sum();
    if total <= limit {
        return lines;
    }
    let half = limit / 2;
    let mut head = Vec::new();
    let mut used = 0;
    for line in &lines {
        if used + line.len() + 1 > half {
            break;
        }
        used += line.len() + 1;
        head.push(line.clone());
    }
    let mut tail = Vec::new();
    used = 0;
    for line in lines[head.len()..].iter().rev() {
        if used + line.len() + 1 > half {
            break;
        }
        used += line.len() + 1;
        tail.push(line.clone());
    }
    tail.reverse();
    let omitted = lines.len() - head.len() - tail.len();
    head.push(format!("[... {omitted} lines omitted ...]"));
    head.extend(tail);
    head
}

async fn run_output_tool(
    shared: Arc<Shared>,
    params: Value,
    info: CallInfo,
    cancel: CancelToken,
) -> Result<ToolResult, ToolError> {
    let manager = shared.manager(&info.session_id);
    let params = canonical_args(&params, OUTPUT_ALIASES).map_err(ToolError::Message)?;
    let requested_id = str_param(&params, "id")
        .ok_or_else(|| ToolError::Message("Missing required parameter: id".into()))?;
    let mode = match str_param(&params, "mode") {
        None => None,
        Some(mode) if OUTPUT_MODES.contains(&mode) => Some(mode),
        Some(other) => {
            return Err(ToolError::Message(format!(
                "Unknown mode \"{other}\"; use one of: {}",
                OUTPUT_MODES.join(", ")
            )));
        }
    };
    // An id, else the latest task with that name.
    let id = control::resolve(&manager, requested_id)
        .map_or_else(|| requested_id.to_owned(), |record| record.id);
    let id = id.as_str();
    let waits = matches!(mode, None | Some("full")) && bool_param(&params, "wait").unwrap_or(false);
    let record = if waits {
        let requested = params
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .map(Duration::from_millis);
        let limit = shared.settings.wait_for(requested);
        tokio::select! {
            biased;
            // The host drops what a cancelled call returns: a result that arrives now is delivered
            // as a message instead.
            () = cancel.cancelled() => return Err(ToolError::Aborted),
            record = manager.wait_for_reader(id, Some(limit), info.call.as_ref()) => record,
        }
    } else {
        manager.get(id)
    };
    let Some(record) = record else {
        return Err(ToolError::Message(unknown_task(id)));
    };
    let mut details = json!({"id": record.id, "status": record.status.as_str()});
    let text = match mode {
        None if record.status.is_active() => format!(
            "{}\nThe task is still {}.",
            status_line(&record),
            record.status.as_str()
        ),
        None => manager.result_text(id).unwrap_or_default(),
        Some("status") => {
            let mut text = status_line(&record);
            if !record.status.is_active()
                && let Some(result) = manager.result_text(id)
            {
                text.push_str("\n\n");
                text.push_str(&result);
            }
            text
        }
        Some(mode) => {
            let mut lines = manager.run_transcript(&record);
            if mode == "tail" {
                let keep = tail_lines(&params);
                lines = lines.split_off(lines.len().saturating_sub(keep));
            } else {
                lines = cap_lines(lines, FULL_OUTPUT_LIMIT);
            }
            details["lines"] = json!(lines.len());
            let body = lines.join("\n");
            if mode == "tail" {
                format!("{}\n{body}", status_line(&record))
            } else {
                body
            }
        }
    };
    if let Some(mode) = mode {
        details["mode"] = json!(mode);
    }
    Ok(text_result(text, details))
}

fn list_text(manager: &TaskManager) -> String {
    rows_text(
        &manager.list(),
        now_ms(),
        "No tasks in this session.",
        manager.is_held(),
    )
}

/// One [`task_row`] per record, newest first; `empty` when there is none. `held`: the owning
/// session is held (§6).
fn rows_text(records: &[TaskRecord], now: u64, empty: &str, held: bool) -> String {
    if records.is_empty() {
        return empty.to_owned();
    }
    let mut records: Vec<&TaskRecord> = records.iter().collect();
    records.sort_by(|a, b| b.started_at_ms.cmp(&a.started_at_ms).then(b.id.cmp(&a.id)));
    records
        .iter()
        .map(|record| task_row(record, now, held))
        .collect::<Vec<_>>()
        .join("\n")
}

/// What `/tasks` lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TasksScope {
    Session,
    All,
}

const TASKS_USAGE: &str = "/tasks [--all]";

fn parse_tasks_args(raw: &str) -> Result<TasksScope, String> {
    match raw.trim() {
        "" => Ok(TasksScope::Session),
        "--all" => Ok(TasksScope::All),
        other => Err(format!(
            "Unknown argument \"{other}\". Usage: {TASKS_USAGE}"
        )),
    }
}

/// Whether the session whose state directory is `root` is held in this process (§6).
fn held_here(root: &Path) -> bool {
    lock(&MANAGERS)
        .as_ref()
        .and_then(|managers| managers.get(root))
        .is_some_and(|manager| manager.is_held())
}

/// The tasks of every state directory in `dirs` grouped by owning session (a header line per
/// session), newest session first. Reads records as stored; nothing is written.
fn all_sessions_text(dirs: &[PathBuf], now: u64) -> String {
    let mut groups: Vec<(String, Vec<TaskRecord>)> = Vec::new();
    let mut held = std::collections::HashSet::new();
    for dir in dirs {
        let fallback = dir
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let held_dir = held_here(dir);
        for record in StateDir::new(dir).load_all() {
            let owner = record
                .owner_session
                .clone()
                .unwrap_or_else(|| fallback.clone());
            if held_dir {
                held.insert(owner.clone());
            }
            match groups.iter_mut().find(|(session, _)| *session == owner) {
                Some((_, records)) => records.push(record),
                None => groups.push((owner, vec![record])),
            }
        }
    }
    if groups.is_empty() {
        return "No tasks in any session.".to_owned();
    }
    let newest = |records: &[TaskRecord]| records.iter().map(|r| r.started_at_ms).max();
    groups.sort_by(|a, b| {
        newest(b.1.as_slice())
            .cmp(&newest(a.1.as_slice()))
            .then(a.0.cmp(&b.0))
    });
    groups
        .iter()
        .map(|(session, records)| {
            format!(
                "session {session}\n{}",
                rows_text(records, now, "", held.contains(session))
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// The `/tasks` notice for `raw` arguments.
fn tasks_command_text(shared: &Shared, session_id: &str, raw: &str) -> (String, NotificationType) {
    match parse_tasks_args(raw) {
        Ok(TasksScope::Session) => (
            list_text(&shared.manager(session_id)),
            NotificationType::Info,
        ),
        Ok(TasksScope::All) => (
            all_sessions_text(&shared.all_state_dirs(), now_ms()),
            NotificationType::Info,
        ),
        Err(error) => (error, NotificationType::Error),
    }
}

fn tool_description(shared: &Shared) -> String {
    let mut text = String::from(
        "Delegate work to a subagent that runs as its own mhc session with a fresh context.\n\
Give `task` a self-contained assignment (target files, the change, how to tell it is done); the subagent cannot see this conversation. \
Use `tasks` with a shared `context` to run several independent subagents concurrently. \
Foreground calls return each `<task-result>` (a foreground task that outlasts the prompt-cache wait budget moves to the background); `background: true` returns an id at once and the result is delivered as a message when the subagent finishes, also in the middle of a turn (do not poll; use task_output only when blocked on it). \
A finished task keeps its session: task_resume sends it a follow-up instead of starting over.\n\nAgents:\n",
    );
    // Built at registration, before the host says whether it trusts the project: the list names
    // every agent discovered, and `spawn_request` starts a project's own only once it is trusted.
    for agent in &shared.discovery.agents {
        text.push_str(&format!(
            "- `{}`{}: {}\n",
            agent.name,
            if agent.read_only { " (read-only)" } else { "" },
            agent.description
        ));
    }
    let categories = category_names(Some(&shared.view));
    if !categories.is_empty() {
        text.push_str(
            "\nCategories (`category` picks the model for that kind of work and adds its instructions; without a usable model the task runs on this session's model):\n",
        );
        for name in categories {
            match category_description(Some(&shared.view), &name) {
                Some(description) => text.push_str(&format!("- `{name}`: {description}\n")),
                None => text.push_str(&format!("- `{name}`\n")),
            }
        }
    }
    text
}

fn task_item_properties() -> Value {
    json!({
        "task": {"type": "string", "description": "Self-contained assignment for the subagent"},
        "agent": {"type": "string", "description": "Agent to run as (default `task`)"},
        "category": {"type": "string", "description": "Category (built-in or configured) that picks the model and adds its instructions"},
        "model": {"type": "string", "description": "Explicit `provider/model` (overrides agent and category models)"},
        "name": {"type": "string", "description": "CamelCase id for the task (generated when omitted)"},
        "background": {"type": "boolean", "description": "Return immediately and deliver the result later"},
        "isolated": {"type": "boolean", "description": "Run in an isolated copy of the workspace (needs an isolation backend)"},
        "pane": {"type": "boolean", "description": "Follow the run in a terminal pane when mhc runs inside tmux/cmux (default: configured behaviour)"},
        "description": {"type": "string", "description": "Short one-line description of the task, shown in task lists (at most 120 characters)"},
        "task_summary": {"type": "string", "description": "Very short label for tight spaces such as the footer (at most 60 characters)"},
        "load_skills": {"type": "array", "items": {"type": "string"}, "description": "Skills whose SKILL.md is prepended to the subagent's prompt, in order"},
        "tools": {"type": "array", "items": {"type": "string"}, "description": "Tool allowlist for the subagent (within what its agent allows)"},
        "apply": {"type": "boolean", "description": "Isolated tasks only: apply the changes to this workspace when the task finishes (overrides task.isolation.apply)"},
        "merge": {"type": "string", "enum": ["patch", "branch"], "description": "Isolated tasks only: how changes come back (overrides task.isolation.merge)"}
    })
}

type Handler = Arc<
    dyn Fn(
            Arc<Shared>,
            Value,
            CallInfo,
            CancelToken,
        ) -> crate::runner::BoxFuture<'static, Result<ToolResult, ToolError>>
        + Send
        + Sync,
>;

fn define(
    shared: &Arc<Shared>,
    name: &str,
    label: &str,
    description: String,
    parameters: Value,
    handler: Handler,
) -> ToolDefinition {
    let shared = Arc::clone(shared);
    let mut definition = ToolDefinition::new(
        name,
        &description,
        parameters,
        Arc::new(move |call: ToolCall<'_>| {
            let shared = Arc::clone(&shared);
            let info = call_info(&call, &shared);
            let params = call.params.clone();
            let signal = call.signal.clone();
            let handler = Arc::clone(&handler);
            Box::pin(async move {
                if shared.switched_off() {
                    return Err(ToolError::Message(
                        "The delegation tools are switched off for this session (--no-omo-task)."
                            .into(),
                    ));
                }
                let cancel = CancelToken::default();
                let future = handler(shared, params, info, cancel.clone());
                tokio::pin!(future);
                tokio::select! {
                    // A call whose signal fired is dropped by the host, result included.
                    biased;
                    () = signal.cancelled() => {
                        cancel.cancel();
                        // Dropping the future here would skip the handler's own cancellation branch,
                        // leaving the children it started running; give it a bounded grace to stop.
                        let _ = tokio::time::timeout(CANCEL_GRACE, &mut future).await;
                        Err(ToolError::Aborted)
                    }
                    result = &mut future => result,
                }
            })
        }),
    );
    label.clone_into(&mut definition.label);
    definition
}

impl TaskExtension {
    fn shared(&self, api: &ExtensionApi) -> Option<Arc<Shared>> {
        let loaded = maho_config::load_native(&api.cwd, &maho_config::process_env());
        self.shared_with(api, loaded.view, Lineage::current())
    }

    /// The session state for configuration `view` in a process at `lineage`; `None` when that
    /// depth may not spawn (no task tools, no eval handle host).
    fn shared_with(
        &self,
        api: &ExtensionApi,
        view: Value,
        lineage: Lineage,
    ) -> Option<Arc<Shared>> {
        let settings = TaskSettings::from_view(Some(&view));
        if !can_spawn_at_depth(settings.max_depth, lineage.depth) {
            return None;
        }
        let agents = |project_trusted| {
            discover(
                &api.cwd,
                self.agent_dir.as_deref(),
                view.get("agents"),
                project_trusted,
            )
        };
        let (discovery, without_project) = (agents(true), agents(false));
        let steer = steer_channel(self.agent_dir.as_deref(), &view);
        Some(Arc::new(Shared {
            config: self.clone(),
            cwd: api.cwd.clone(),
            view,
            settings,
            live_allowed_providers: configured_allowed_providers(api.cwd.clone()),
            discovery,
            without_project,
            project_trusted: std::sync::atomic::AtomicBool::new(false),
            lineage,
            available: OnceLock::new(),
            steer,
            spend: Arc::default(),
            runtime: Some(api.runtime.clone()),
            sender: Some(Arc::new(ExtensionApi::new(
                api.registered.clone(),
                api.profile.clone(),
                api.events.clone(),
                api.runtime.clone(),
            ))),
        }))
    }

    /// The scope another extension of `api`'s session starts tasks from; `None` when this session
    /// is too deep to spawn.
    pub fn scope(&self, api: &ExtensionApi) -> Option<TaskScope> {
        let shared = self.shared(api)?;
        Some(TaskScope {
            info: Arc::new(CallInfo::plain(shared.cwd.clone(), "")),
            shared,
        })
    }

    /// The tool definitions for `api`'s session; empty when this session is too deep to spawn.
    pub fn tool_definitions(&self, api: &ExtensionApi) -> Vec<ToolDefinition> {
        self.shared(api)
            .map(|shared| definitions(&shared))
            .unwrap_or_default()
    }
}

fn definitions(shared: &Arc<Shared>) -> Vec<ToolDefinition> {
    let mut task_properties = task_item_properties();
    if let Some(properties) = task_properties.as_object_mut() {
        properties.insert("context".into(), json!({"type": "string", "description": "Shared background for every task of a batch (goal, constraints, interfaces)"}));
        properties.insert("tasks".into(), json!({"type": "array", "description": "Batch of independent tasks run concurrently", "items": {"type": "object", "properties": task_item_properties()}}));
        properties.insert("promote".into(), json!({"type": "boolean", "description": "Foreground tasks only: `false` keeps waiting for the result however long it takes instead of moving the task to the background once a longer wait would let the prompt cache expire (default true)"}));
    }
    let id_schema = |extra: Value| {
        let mut properties = json!({"id": {"type": "string", "description": "Task id"}});
        if let (Some(target), Some(extra)) = (properties.as_object_mut(), extra.as_object()) {
            target.extend(extra.clone());
        }
        json!({"type": "object", "properties": properties, "required": ["id"]})
    };
    vec![
        define(shared, "task", "Task", tool_description(shared), json!({"type": "object", "properties": task_properties}),
            Arc::new(|shared, params, info, cancel| Box::pin(run_task_tool(shared, params, info, cancel)))),
        define(shared, "task_output", "Task Output",
            "Get a delegated task's result (`<task-result>`) or its current status by id or name. `wait: true` blocks until it settles or `timeout_ms` passes. `mode` returns at once: `status` (status line, plus the result once settled), `tail` (status line and the last `tail_lines` lines of the current run), `full` (the current run's transcript, up to 64 KiB; waits only with `wait: true`).".to_owned(),
            // `id` is not marked required so the older `task_id` still validates; the handler
            // reports a missing id.
            json!({"type": "object", "properties": {
                "id": {"type": "string", "description": "Task id or name"},
                "wait": {"type": "boolean"}, "timeout_ms": {"type": "number"},
                "mode": {"type": "string", "enum": OUTPUT_MODES},
                "tail_lines": {"type": "integer", "description": "Lines for mode `tail` (default 20, 1-200)"}
            }}),
            Arc::new(|shared, params, info, cancel| Box::pin(run_output_tool(shared, params, info, cancel)))),
        define(shared, "task_list", "Task List",
            "List this session's delegated tasks, newest first, one line each: label and id, status, agent, category or model, bg/fg, pid while running, runs, turns, tool calls, spend, elapsed time and the current activity.".to_owned(),
            json!({"type": "object", "properties": {}}),
            Arc::new(|shared, _, info, _| Box::pin(async move {
                let manager = shared.manager(&info.session_id);
                Ok(text_result(list_text(&manager), json!({})))
            }))),
        define(shared, "task_resume", "Task Resume",
            "Send a follow-up to a finished, failed, cancelled or interrupted task; it continues in its own session with its full context.".to_owned(),
            id_schema(json!({"prompt": {"type": "string", "description": "Follow-up instruction (default: continue and finish)"}, "background": {"type": "boolean"}})),
            Arc::new(|shared, params, info, cancel| Box::pin(async move {
                let manager = shared.manager(&info.session_id);
                let id = str_param(&params, "id").ok_or_else(|| ToolError::Message("Missing required parameter: id".into()))?;
                let background = bool_param(&params, "background").unwrap_or(false);
                let record = manager.resume(id, str_param(&params, "prompt"), background).map_err(ToolError::Message)?;
                if background {
                    return Ok(text_result(format!("Resumed task {} in the background (run {}).", record.id, record.runs), json!({"id": record.id, "task_id": record.id, "run_epoch": record.runs})));
                }
                let reader = manager.reader(&record.id);
                let ids = [record.id.clone()];
                let promoted = wait_foreground(&manager, &ids, info.wait_budget, info.on_update.as_ref(), &cancel).await?;
                let text = if promoted.is_empty() {
                    let text = manager.result_text(&record.id).unwrap_or_default();
                    reader.returned(info.call.as_ref());
                    text
                } else {
                    promotion_notice(&record.id, info.wait_budget)
                };
                Ok(text_result(text, json!({"id": record.id, "task_id": record.id, "run_epoch": record.runs, "promoted": promoted})))
            }))),
        define(shared, "task_cancel", "Task Cancel",
            "Cancel a delegated task by id or name: a queued task never starts, a running child is stopped, an interrupted task is marked cancelled. Messages still queued for it are dropped. Cancel is final; task_send does not continue a cancelled task.".to_owned(),
            id_schema(json!({"reason": {"type": "string", "description": "Why the task is cancelled (recorded as its error)"}})),
            Arc::new(|shared, params, info, _| Box::pin(async move {
                let manager = shared.manager(&info.session_id);
                let id = str_param(&params, "id").ok_or_else(|| ToolError::Message("Missing required parameter: id".into()))?;
                let outcome = control::cancel(&manager, &caller(&shared, &info), id, str_param(&params, "reason")).await;
                Ok(outcome_result(outcome))
            }))),
        define(shared, "task_send", "Task Send",
            "Send a message to a delegated task (id or name) or a team member (`<team>/<member>`, `<team>/*`). A queued task gets it with its first run; a running child gets it in its current turn when it can be reached, otherwise as a follow-up run once the current run finishes; a finished, failed or interrupted task continues in its own session with the message. Cancelled tasks are not continued. Messages over 32 KiB are refused: write long content to a file and send its path.".to_owned(),
            json!({"type": "object", "properties": {
                "to": {"type": "string", "description": "Task id or name, or `<team>/<member>` / `<team>/*`"},
                "message": {"type": "string", "description": "The message (at most 32 KiB)"},
                "all_sessions": {"type": "boolean", "description": "Allow messaging a task spawned by another session"}
            }, "required": ["to", "message"]}),
            Arc::new(|shared, params, info, _| Box::pin(run_send_tool(shared, params, info)))),
    ]
    .into_iter()
    .chain(addon_definitions(shared))
    .collect()
}

fn addon_definitions(shared: &Arc<Shared>) -> Vec<ToolDefinition> {
    let mut definitions = Vec::new();
    for addon in &shared.config.addons {
        for tool in addon.tools() {
            let handler = Arc::clone(&tool.handler);
            definitions.push(define(
                shared,
                &tool.name,
                &tool.label,
                tool.description.clone(),
                tool.parameters.clone(),
                Arc::new(move |shared, params, info, cancel| {
                    handler(
                        TaskScope {
                            shared,
                            info: Arc::new(info),
                        },
                        params,
                        cancel,
                    )
                }),
            ));
        }
    }
    definitions
}

/// Starts the gateway inbox of a delegated run (task-control.md §1.1) at session start and
/// removes its endpoint record at shutdown.
fn register_delegated_inbox(api: &mut ExtensionApi) {
    let Some(task_id) = std::env::var(TASK_ID_ENV)
        .ok()
        .filter(|id| !id.trim().is_empty())
    else {
        return;
    };
    let sender = Arc::new(ExtensionApi::new(
        api.registered.clone(),
        api.profile.clone(),
        api.events.clone(),
        api.runtime.clone(),
    ));
    let inbox: Arc<Mutex<Option<control::DelegatedInbox>>> = Arc::default();
    let start_inbox = Arc::clone(&inbox);
    api.on(
        maho_ext_api::EventKind::SessionStart,
        Arc::new(move |_event, ctx| {
            let inbox = Arc::clone(&start_inbox);
            let sender = Arc::clone(&sender);
            let task_id = task_id.clone();
            Box::pin(async move {
                if control::delegated_receiver(ctx.mode, Some(task_id.as_str())) {
                    let env = |key: &str| std::env::var(key).ok();
                    let settings = maho_gateway::Settings::load(&ctx.cwd);
                    if settings.enabled {
                        let store = maho_gateway::Store::new(maho_gateway::default_root(
                            &ctx.agent_dir,
                            &env,
                        ));
                        let deliver: control::DeliverFn = Arc::new(move |message, options| {
                            sender
                                .send_message(message, options)
                                .map_err(|error| error.to_string())
                        });
                        match control::DelegatedInbox::start(
                            store,
                            ctx.session_manager.session_id(),
                            &ctx.cwd.to_string_lossy(),
                            settings.poll,
                            deliver,
                        ) {
                            Ok(started) => *lock(&inbox) = Some(started),
                            Err(error) => maho_ext_api::diagnostic(&format!(
                                "task: cannot open the delegated-run inbox: {error}"
                            )),
                        }
                    }
                }
                Ok(maho_ext_api::EventResult::None)
            })
        }),
    );
    api.on(
        maho_ext_api::EventKind::SessionShutdown,
        Arc::new(move |_event, _ctx| {
            lock(&inbox).take();
            Box::pin(async { Ok(maho_ext_api::EventResult::None) })
        }),
    );
}

/// Whether `--no-omo-task` switched the delegation tools off in `runtime`'s session.
fn switched_off(runtime: &ExtensionRuntime) -> bool {
    runtime.get_flag(TASK_FLAG) == Some(FlagValue::Boolean(false))
}

/// The session's permission mode and tool exclusions for its children, read live so a run that
/// starts later (queued, resumed) gets what the session has then. Once the session's runtime is
/// gone, the last values read while it was active are kept rather than none. `None` when the
/// runtime is already retired: such a source could only ever report no mode.
fn permission_source(runtime: ExtensionRuntime) -> Option<crate::manager::PermissionSource> {
    let read = move || ChildPermissions::read(&runtime).ok();
    let last = Mutex::new(read()?);
    let source: crate::manager::PermissionSource = Arc::new(move || {
        let mut last = lock(&last);
        if let Some(current) = read() {
            *last = current;
        }
        last.clone()
    });
    Some(source)
}

/// The allowlist a session holds launches to: `kept`, the list it started with, held to what `live`
/// reads now (omo `stricterAllowedProviders`, #16403).
fn held_to_live_list(
    kept: Option<&[String]>,
    live: &AllowedProvidersSource,
) -> Option<Vec<String>> {
    stricter_allowed_providers(kept, live().as_deref())
}

/// The live source of a session at `cwd`: the `task.allowedProviders` a fresh read of the
/// configuration there yields, a malformed value included (it reads as an empty list).
fn configured_allowed_providers(cwd: PathBuf) -> AllowedProvidersSource {
    Arc::new(move || {
        let loaded = maho_config::load_native_cached(&cwd, &maho_config::process_env());
        maho_config::allowed_providers::allowed_providers(Some(&loaded.view))
    })
}

const SWITCHED_OFF_NOTICE: &str =
    "The delegation tools are switched off for this session (--no-omo-task).";

/// While the tools are switched off nothing of theirs runs, but the wake-source producers must
/// still answer a state request so consumers never wait on them (task-integration.md §15).
fn register_idle_wake_answer(api: &mut ExtensionApi) {
    let runtime = api.runtime.clone();
    let events = api.events.clone();
    let subscription = api.events.on(
        "wake_source_state_request",
        Arc::new(move |_| {
            if !switched_off(&runtime) {
                return;
            }
            for source in WAKE_SOURCES {
                events.emit(
                    "wake_source_state",
                    &json!({"source": source, "kind": "children", "activeCount": 0, "items": []}),
                );
            }
        }),
    );
    let kept = Arc::new(Mutex::new(Some(subscription)));
    api.on(
        EventKind::SessionShutdown,
        Arc::new(move |_event, _ctx| {
            lock(&kept).take();
            Box::pin(async { Ok(EventResult::None) })
        }),
    );
}

/// Session lifecycle of the delegation tools: results an ended process of this session left
/// behind are picked up at start (task-integration.md §5), results the host refused are sent again
/// when a run of the parent ends, and a held session holds its tasks and the addons' work (§6).
fn register_lifecycle(api: &mut ExtensionApi, shared: &Arc<Shared>) {
    let start_shared = Arc::clone(shared);
    api.on(
        maho_ext_api::EventKind::SessionStart,
        Arc::new(move |event, ctx| {
            // A new or forked session has nothing of its own to pick up; a diagnostic start runs
            // no turn.
            let recover = matches!(
                event,
                maho_ext_api::ExtensionEvent::SessionStart(start)
                    if !start.sizes_only
                        && !matches!(
                            start.reason,
                            maho_ext_api::SessionReason::New | maho_ext_api::SessionReason::Fork
                        )
            );
            let shared = Arc::clone(&start_shared);
            Box::pin(async move {
                if recover && !shared.switched_off() {
                    let session = ctx.session_manager.session_id().to_owned();
                    shared.manager(&session).recover(&session);
                }
                Ok(maho_ext_api::EventResult::None)
            })
        }),
    );
    let turn_shared = Arc::clone(shared);
    api.on(
        maho_ext_api::EventKind::TurnEnd,
        Arc::new(move |_event, ctx| {
            if !turn_shared.switched_off() {
                let session = ctx.session_manager.session_id();
                turn_shared
                    .manager(session)
                    .settle_returned(session, false, |calls| {
                        recorded_calls(ctx.session_manager.as_ref(), calls)
                    });
            }
            Box::pin(async { Ok(maho_ext_api::EventResult::None) })
        }),
    );
    let idle_shared = Arc::clone(shared);
    api.on(
        maho_ext_api::EventKind::AgentSettled,
        Arc::new(move |_event, ctx| {
            if !idle_shared.switched_off() {
                let session = ctx.session_manager.session_id();
                let manager = idle_shared.manager(session);
                manager.settle_returned(session, true, |calls| {
                    recorded_calls(ctx.session_manager.as_ref(), calls)
                });
                manager.resend_refused();
            }
            Box::pin(async { Ok(maho_ext_api::EventResult::None) })
        }),
    );
    let hold_shared = Arc::clone(shared);
    api.on(
        maho_ext_api::EventKind::SessionHoldChanged,
        Arc::new(move |event, ctx| {
            let change = match event {
                maho_ext_api::ExtensionEvent::SessionHoldChanged {
                    change, pause_seq, ..
                } => Some((change.clone(), *pause_seq)),
                _ => None,
            };
            let shared = Arc::clone(&hold_shared);
            Box::pin(async move {
                if let Some((change, sequence)) = change {
                    apply_hold(&shared, ctx.session_manager.session_id(), &change, sequence);
                }
                Ok(maho_ext_api::EventResult::None)
            })
        }),
    );
    let shutdown_shared = Arc::clone(shared);
    api.on(
        maho_ext_api::EventKind::SessionShutdown,
        Arc::new(move |event, ctx| {
            let reload = matches!(
                event,
                maho_ext_api::ExtensionEvent::SessionShutdown(shutdown)
                    if shutdown.reason == maho_ext_api::SessionReason::Reload
            );
            let shared = Arc::clone(&shutdown_shared);
            Box::pin(async move {
                if !reload {
                    let session_id = ctx.session_manager.session_id();
                    let root = shared.state_root(session_id);
                    crate::usage_hint::forget(session_id);
                    crate::warnings::forget(session_id);
                    crate::rpc::unbind_updates(&root);
                    let manager = lock(&MANAGERS)
                        .as_ref()
                        .and_then(|managers| managers.get(&root))
                        .cloned();
                    if let Some(manager) = manager {
                        let updated_key = format!("{UPDATED_LISTENER}:{session_id}");
                        if manager.unbind_session(session_id, SPEND_LISTENER, &updated_key) {
                            let mut managers = lock(&MANAGERS);
                            if let Some(managers) = managers.as_mut()
                                && managers
                                    .get(&root)
                                    .is_some_and(|current| Arc::ptr_eq(current, &manager))
                            {
                                managers.remove(&root);
                            }
                        }
                    }
                }
                Ok(maho_ext_api::EventResult::None)
            })
        }),
    );
}

/// Applies a `session_hold_changed` event (`paused`/`resumed` at `sequence`) to the session's
/// task manager and, when it changed the hold, to the addons.
fn apply_hold(shared: &Arc<Shared>, session_id: &str, change: &str, sequence: u64) {
    let manager = shared.manager(session_id);
    let change = match change {
        "paused" => {
            manager.hold(sequence);
            HoldChange::Paused
        }
        "resumed" if manager.release(sequence) => HoldChange::Released,
        _ => return,
    };
    let scope = TaskScope {
        shared: Arc::clone(shared),
        info: Arc::new(CallInfo::plain(shared.cwd.clone(), session_id)),
    };
    for addon in &shared.config.addons {
        addon.session_hold(&scope, change);
    }
}

/// The session the extension runs in, as RPC handlers (which get no context) need it.
#[derive(Clone, Default)]
struct Attached {
    session_id: Option<String>,
    parent_model: Option<String>,
    fast_catalog: Option<Arc<Vec<CatalogModel>>>,
}

type AttachedSlot = Arc<Mutex<Attached>>;

fn attach(slot: &AttachedSlot, ctx: &ExtensionContext) {
    let model = ctx
        .current_model()
        .ok()
        .flatten()
        .or_else(|| ctx.model.clone());
    *lock(slot) = Attached {
        session_id: Some(ctx.session_manager.session_id().to_owned()),
        parent_model: model.map(|model| format!("{}/{}", model.provider, model.id)),
        fast_catalog: fast_catalog(ctx),
    };
}

/// The scope of the attached session; `None` before a session started or while switched off.
fn attached_scope(shared: &Arc<Shared>, slot: &AttachedSlot) -> Option<TaskScope> {
    if shared.switched_off() {
        return None;
    }
    let attached = lock(slot).clone();
    let session_id = attached.session_id?;
    let mut info = CallInfo::plain(shared.cwd.clone(), &session_id);
    info.parent_model = attached.parent_model;
    info.fast_catalog = attached.fast_catalog;
    Some(TaskScope {
        shared: Arc::clone(shared),
        info: Arc::new(info),
    })
}

const NO_SESSION: &str = "no session with delegation tools is attached";

fn register_rpc_method(
    api: &mut ExtensionApi,
    name: &str,
    handler: maho_ext_api::ExtensionRpcRequestHandler,
) {
    if let Err(error) = api.rpc_handle(name, handler) {
        maho_ext_api::diagnostic(&format!("task: {}", error.message));
    }
}

/// `omo.task.*`, `omo.modelRouting.resolve` and the addons' methods (task-integration.md §17).
fn register_rpc(api: &mut ExtensionApi, shared: &Arc<Shared>, slot: &AttachedSlot) {
    let (send_shared, send_slot) = (Arc::clone(shared), Arc::clone(slot));
    register_rpc_method(
        api,
        crate::rpc::TASK_SEND,
        Arc::new(move |data| {
            let answer = match attached_scope(&send_shared, &send_slot) {
                Some(scope) => crate::rpc::handle_send(&scope.manager(), &scope.caller(), &data),
                None => crate::rpc::task_error("unavailable", NO_SESSION),
            };
            Box::pin(async move { Ok(answer) })
        }),
    );
    let (cancel_shared, cancel_slot) = (Arc::clone(shared), Arc::clone(slot));
    register_rpc_method(
        api,
        crate::rpc::TASK_CANCEL,
        Arc::new(move |data| {
            let scope = attached_scope(&cancel_shared, &cancel_slot);
            Box::pin(async move {
                Ok(match scope {
                    Some(scope) => {
                        crate::rpc::handle_cancel(&scope.manager(), &scope.caller(), &data).await
                    }
                    None => crate::rpc::task_error("unavailable", NO_SESSION),
                })
            })
        }),
    );
    let (output_shared, output_slot) = (Arc::clone(shared), Arc::clone(slot));
    register_rpc_method(
        api,
        crate::rpc::TASK_OUTPUT,
        Arc::new(move |data| {
            let answer = match attached_scope(&output_shared, &output_slot) {
                Some(scope) => {
                    crate::rpc::handle_output(&scope.manager(), scope.session_id(), &data)
                }
                None => crate::rpc::task_error("unavailable", NO_SESSION),
            };
            Box::pin(async move { Ok(answer) })
        }),
    );
    let (routing_shared, routing_slot) = (Arc::clone(shared), Arc::clone(slot));
    register_rpc_method(
        api,
        crate::rpc::MODEL_ROUTING,
        Arc::new(move |_data| {
            let shared = &routing_shared;
            let attached = lock(&routing_slot).clone();
            let loaded = maho_config::load_native(&shared.cwd, &maho_config::process_env());
            let config_errors = loaded
                .diagnostics
                .iter()
                .filter(|diagnostic| {
                    matches!(
                        diagnostic.kind,
                        maho_config::diagnostics::DiagnosticKind::Read
                            | maho_config::diagnostics::DiagnosticKind::Parse
                            | maho_config::diagnostics::DiagnosticKind::Validation
                    )
                })
                .map(|diagnostic| diagnostic.message.clone())
                .collect();
            let available = shared.available();
            let answer = crate::rpc::model_routing(&crate::rpc::RoutingInputs {
                cwd: &shared.cwd,
                view: &loaded.view,
                config_errors,
                discovery: shared.agents(),
                available: &available,
                parent_model: attached.parent_model.as_deref(),
                fast_catalog: attached.fast_catalog.as_deref().map(Vec::as_slice),
            });
            Box::pin(async move { Ok(answer) })
        }),
    );
    let sender = shared.sender.clone();
    let emitter: RpcEmitter = Arc::new(move |name: &str, payload: &Value| {
        if let Some(sender) = &sender
            && let Err(error) = sender.rpc_emit(name, payload)
        {
            maho_ext_api::diagnostic(&format!("task: {name}: {}", error.message));
        }
    });
    for addon in &shared.config.addons {
        for method in addon.rpc_methods() {
            let (method_shared, method_slot) = (Arc::clone(shared), Arc::clone(slot));
            let (handler, emitter) = (Arc::clone(&method.handler), Arc::clone(&emitter));
            register_rpc_method(
                api,
                &method.name,
                Arc::new(move |data| {
                    let answer = handler(
                        attached_scope(&method_shared, &method_slot),
                        data,
                        Arc::clone(&emitter),
                    );
                    Box::pin(async move { Ok(answer.await) })
                }),
            );
        }
    }
}

/// Session lifecycle: the `task.ttl_ms` sweep and the `--no-omo-task` switch at session start,
/// the once-per-session usage guidance before the first turn (task-integration.md §14-§16).
fn register_session_hooks(api: &mut ExtensionApi, shared: &Arc<Shared>, slot: &AttachedSlot) {
    let (start_shared, start_slot) = (Arc::clone(shared), Arc::clone(slot));
    api.on(
        EventKind::SessionStart,
        Arc::new(move |_event, ctx| {
            attach(&start_slot, ctx);
            start_shared.observe_trust(ctx);
            let shared = &start_shared;
            if shared.switched_off() {
                if let Some(sender) = &shared.sender {
                    let ours = shared.tool_names();
                    let result = sender.get_active_tools().and_then(|active| {
                        sender.set_active_tools(
                            active
                                .into_iter()
                                .filter(|name| !ours.contains(name))
                                .collect(),
                        )
                    });
                    if let Err(error) = result {
                        maho_ext_api::diagnostic(&format!("task: {}", error.message));
                    }
                }
            } else {
                let manager = shared.manager(ctx.session_manager.session_id());
                let ttl = u64::try_from(shared.settings.ttl.as_millis()).unwrap_or(u64::MAX);
                sweep_expired(manager.state(), ttl, now_ms());
            }
            Box::pin(async { Ok(EventResult::None) })
        }),
    );
    let (turn_shared, turn_slot) = (Arc::clone(shared), Arc::clone(slot));
    api.on(
        EventKind::BeforeAgentStart,
        Arc::new(move |event, ctx| {
            attach(&turn_slot, ctx);
            turn_shared.observe_trust(ctx);
            let (preview, foreign) = match event {
                ExtensionEvent::BeforeAgentStart(start) => {
                    (start.preview, start.offers_agy_tools())
                }
                _ => (false, false),
            };
            let enabled = !foreign
                && !turn_shared.switched_off()
                && turn_shared.runtime.as_ref().is_none_or(|runtime| {
                    runtime.get_flag(USAGE_HINT_FLAG) != Some(FlagValue::Boolean(false))
                });
            let message = usage_message(ctx.session_manager.session_id(), enabled, preview);
            Box::pin(async move {
                Ok(match message {
                    Some(message) => EventResult::BeforeAgentStart(BeforeAgentStartEventResult {
                        message: Some(message),
                        ..BeforeAgentStartEventResult::default()
                    }),
                    None => EventResult::None,
                })
            })
        }),
    );
}

impl Extension for TaskExtension {
    fn register(&self, api: &mut ExtensionApi) {
        // Old sessions replay styled even where this session cannot delegate.
        for &custom_type in crate::render::MESSAGE_TYPES {
            api.register_message_renderer(
                custom_type,
                crate::render::message_renderer(custom_type),
            );
        }
        register_delegated_inbox(api);
        api.register_flag(
            TASK_FLAG,
            FlagType::Boolean {
                default: Some(true),
            },
            Some("Delegation tools (task, workflow, workpool, team); --no-omo-task switches them off".into()),
        );
        api.register_flag(
            USAGE_HINT_FLAG,
            FlagType::Boolean {
                default: Some(true),
            },
            Some("Once-per-session guidance for the delegation tools; --no-omo-task-usage-hint switches it off".into()),
        );
        register_idle_wake_answer(api);
        maho_ext_api::register_background_jobs("task", Arc::new(TaskBackgroundJobs));
        let shared = self.shared(api);
        register_shared(api, shared);
    }
}

/// Registers the task tools, commands, status sources and the eval handle host of `shared`
/// (nothing when the session is too deep to spawn).
fn register_shared(api: &mut ExtensionApi, shared: Option<Arc<Shared>>) {
    let Some(shared) = shared else {
        return;
    };
    for definition in definitions(&shared) {
        let renderers = crate::render::tool_renderers(&definition.name);
        if let Err(error) = api.register_tool_with_renderers(definition, renderers) {
            maho_ext_api::diagnostic(&format!("task: {error}"));
        }
    }
    let spend_shared = Arc::clone(&shared);
    api.on(
        maho_ext_api::EventKind::SessionStart,
        Arc::new(move |_event, ctx| {
            let shared = Arc::clone(&spend_shared);
            Box::pin(async move {
                // task-integration.md §2.3: a resumed session shows its past spend at once.
                let session_id = ctx.session_manager.session_id().to_owned();
                shared.spend.bind(SpendTarget {
                    ui: Arc::clone(&ctx.ui),
                    agent_dir: shared.agent_base(),
                    state_root: shared.state_root(&session_id),
                    session_id: session_id.clone(),
                });
                let _ = shared.manager(&session_id);
                shared.spend.publish();
                Ok(maho_ext_api::EventResult::None)
            })
        }),
    );
    register_lifecycle(api, &shared);
    let slot: AttachedSlot = Arc::default();
    register_session_hooks(api, &shared, &slot);
    register_rpc(api, &shared, &slot);
    let command_shared = Arc::clone(&shared);
    api.register_command(
        "tasks",
        Some("List delegated tasks of this session; --all lists every session's tasks".to_owned()),
        Some("[--all]".to_owned()),
        Arc::new(move |raw, ctx| {
            let shared = Arc::clone(&command_shared);
            let session_id = ctx.session_manager.session_id().to_owned();
            Box::pin(async move {
                let (text, kind) = if shared.switched_off() {
                    (SWITCHED_OFF_NOTICE.to_owned(), NotificationType::Info)
                } else {
                    tasks_command_text(&shared, &session_id, raw)
                };
                ctx.ui.notify(&text, kind);
                Ok(())
            })
        }),
    );
    let kill_shared = Arc::clone(&shared);
    api.register_command(
        KILL_COMMAND,
        Some("Cancel one of this session's delegated tasks".to_owned()),
        None,
        Arc::new(move |_raw, ctx| {
            let switched = kill_shared.switched_off();
            let manager = kill_shared.manager(ctx.session_manager.session_id());
            let session_id = ctx.session_manager.session_id().to_owned();
            let root_session = kill_shared.lineage.root_of(&session_id);
            Box::pin(async move {
                if switched {
                    ctx.ui.notify(SWITCHED_OFF_NOTICE, NotificationType::Info);
                    return Ok(());
                }
                let caller = Caller {
                    root_session,
                    session_id,
                };
                control::task_kill(&manager, &caller, &ContextUi(ctx)).await;
                Ok(())
            })
        }),
    );
    for addon in &shared.config.addons {
        for command in addon.commands() {
            let command_shared = Arc::clone(&shared);
            let handler = Arc::clone(&command.handler);
            api.register_command(
                &command.name,
                Some(command.description.clone()),
                None,
                Arc::new(move |raw, ctx| {
                    let text = if command_shared.switched_off() {
                        SWITCHED_OFF_NOTICE.to_owned()
                    } else {
                        command_shared.observe_trust(ctx);
                        let scope = TaskScope {
                            info: Arc::new(CallInfo::plain(
                                command_shared.cwd.clone(),
                                ctx.session_manager.session_id(),
                            )),
                            shared: Arc::clone(&command_shared),
                        };
                        handler(scope, raw.to_string())
                    };
                    Box::pin(async move {
                        ctx.ui.notify(&text, NotificationType::Info);
                        Ok(())
                    })
                }),
            );
        }
    }
    let base = TaskScope {
        info: Arc::new(CallInfo::plain(shared.cwd.clone(), "")),
        shared: Arc::clone(&shared),
    };
    crate::activity::register_activity(
        api,
        crate::activity::TASK_STATUS_KEY,
        crate::activity::TASK_WAKE_SOURCE,
        Arc::new(crate::activity::TaskActivity::new(base.clone())),
    );
    for addon in &shared.config.addons {
        addon.register(api, &base);
    }
    api.provide_eval_handle_host(base.eval_handle_host());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::sample;

    fn stored(dir: &Path, id: &str, owner: &str, started: u64) {
        let mut record = sample(id);
        record.owner_session = Some(owner.to_owned());
        record.started_at_ms = started;
        StateDir::new(dir).save(&record).expect("save");
    }

    /// task-integration.md §12.2 test 1.
    #[test]
    fn given_two_sessions_with_one_task_each_then_all_lists_both_under_session_headers() {
        let dir = tempfile::tempdir().expect("tmp");
        let first = default_state_root(dir.path(), "S1");
        let second = default_state_root(dir.path(), "S2");
        stored(&first, "Alpha", "S1", 10);
        stored(&second, "Beta", "S2", 20);
        let own = rows_text(&StateDir::new(&first).load_all(), 100, "none", false);
        assert_eq!(own.lines().count(), 1);
        assert!(own.contains("Alpha"));
        let all = all_sessions_text(&[first, second], 100);
        assert_eq!(
            all.lines()
                .filter(|line| line.starts_with("session "))
                .count(),
            2,
            "{all}"
        );
        let s2 = all.find("session S2").expect("S2 header");
        let s1 = all.find("session S1").expect("S1 header");
        assert!(s2 < s1, "newest session first: {all}");
        assert!(all.contains("Alpha") && all.contains("Beta"));
        assert_eq!(all_sessions_text(&[], 0), "No tasks in any session.");
    }

    /// task-integration.md §12.2 test 3.
    #[test]
    fn given_an_unknown_argument_then_tasks_names_the_accepted_form() {
        assert_eq!(parse_tasks_args(""), Ok(TasksScope::Session));
        assert_eq!(parse_tasks_args(" --all "), Ok(TasksScope::All));
        let error = parse_tasks_args("--bogus").expect_err("refused");
        assert!(error.contains("/tasks [--all]"), "{error}");
    }

    #[test]
    fn given_several_tasks_then_rows_are_newest_first() {
        let mut old = sample("Old");
        old.started_at_ms = 1;
        let mut new = sample("New");
        new.started_at_ms = 2;
        let text = rows_text(&[old, new], 3, "none", false);
        assert!(
            text.find("New").expect("new") < text.find("Old").expect("old"),
            "{text}"
        );
        assert_eq!(rows_text(&[], 0, "none", false), "none");
    }

    #[derive(Default)]
    struct CostUi {
        costs: Mutex<Vec<Option<f64>>>,
    }

    impl ExtensionUi for CostUi {
        fn supports_subagent_cost(&self) -> bool {
            true
        }
        fn set_subagent_cost(&self, cost: Option<f64>) {
            lock(&self.costs).push(cost);
        }
        fn select<'a>(
            &'a self,
            _: &'a str,
            _: &'a [String],
            _: maho_ext_api::ExtensionUiDialogOptions,
        ) -> maho_ext_api::UiFuture<'a, Option<String>> {
            Box::pin(async { None })
        }
        fn confirm<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
            _: maho_ext_api::ExtensionUiDialogOptions,
        ) -> maho_ext_api::UiFuture<'a, bool> {
            Box::pin(async { false })
        }
        fn input<'a>(
            &'a self,
            _: &'a str,
            _: Option<&'a str>,
            _: maho_ext_api::ExtensionUiDialogOptions,
        ) -> maho_ext_api::UiFuture<'a, Option<String>> {
            Box::pin(async { None })
        }
        fn notify(&self, _: &str, _: NotificationType) {}
        fn set_status(&self, _: &str, _: Option<&str>) {}
        fn set_widget(
            &self,
            _: &str,
            _: Option<maho_ext_api::WidgetContent>,
            _: maho_ext_api::ExtensionWidgetOptions,
        ) {
        }
        fn set_header(&self, _: Option<maho_ext_api::ComponentFactory>) {}
        fn set_footer(&self, _: Option<maho_ext_api::ComponentFactory>) {}
        fn set_title(&self, _: &str) {}
        fn paste_to_editor(&self, _: &str) {}
        fn set_editor_text(&self, _: &str) {}
        fn get_editor_text(&self) -> String {
            String::new()
        }
        fn custom(
            &self,
            _: maho_ext_api::ComponentFactory,
            _: maho_ext_api::CustomUiOptions,
        ) -> maho_ext_api::ExtensionFuture<'_, maho_ext_api::JsonValue> {
            Box::pin(async { Err("UI unavailable".into()) })
        }
        fn theme(&self) -> maho_ext_api::Theme {
            maho_ext_api::Theme::default()
        }
    }

    fn costly(dir: &Path, id: &str, root: &str, cost: f64) {
        let mut record = sample(id);
        record.session_id = format!("{id}-session");
        record.root_session = Some(root.to_owned());
        record.cost_usd = Some(cost);
        StateDir::new(dir).save(&record).expect("save");
    }

    /// task-integration.md §2.4 tests 3, 4 and 7: the footer gets the tree's spend at session
    /// start, unchanged values are not republished, and no spend hides the segment.
    #[test]
    fn given_tasks_with_spend_when_the_session_starts_then_the_footer_gets_their_sum() {
        let dir = tempfile::tempdir().expect("tmp");
        let own = default_state_root(dir.path(), "P");
        costly(&own, "A", "P", 0.15);
        costly(&own, "B", "P", 0.30);
        costly(&own, "C", "Other", 9.0);
        let ui = Arc::new(CostUi::default());
        let publisher = SpendPublisher::default();
        publisher.bind(SpendTarget {
            ui: Arc::clone(&ui) as Arc<dyn ExtensionUi>,
            agent_dir: dir.path().to_path_buf(),
            state_root: own.clone(),
            session_id: "P".into(),
        });
        publisher.publish();
        publisher.publish();
        let costs = lock(&ui.costs).clone();
        assert_eq!(costs.len(), 1, "{costs:?}");
        assert!((costs[0].expect("spend") - 0.45).abs() < 1e-9);

        let empty = tempfile::tempdir().expect("tmp");
        let ui = Arc::new(CostUi::default());
        let publisher = SpendPublisher::default();
        publisher.bind(SpendTarget {
            ui: Arc::clone(&ui) as Arc<dyn ExtensionUi>,
            agent_dir: empty.path().to_path_buf(),
            state_root: default_state_root(empty.path(), "P"),
            session_id: "P".into(),
        });
        publisher.publish();
        assert_eq!(*lock(&ui.costs), vec![None]);
    }
    use crate::runner::{BoxFuture, RunOutcome, RunSpec};
    use maho_ext_api::{
        ExtensionActions, ExtensionFailure, ExtensionRuntime, ExtensionSessionProfile,
        LoadedExtension, SendUserMessageOptions, ToolInfo, UserMessageContent,
    };
    use tokio::sync::{Semaphore, mpsc};

    const LIMIT: Duration = Duration::from_secs(10);
    const SESSION: &str = "parent";

    struct Sink {
        sent: Mutex<Vec<(CustomMessage, SendMessageOptions)>>,
        /// How many of the next sends are refused (they are recorded all the same).
        refusals: Mutex<usize>,
        signal: mpsc::UnboundedSender<()>,
    }

    impl Sink {
        fn new() -> (Arc<Self>, mpsc::UnboundedReceiver<()>) {
            let (signal, rx) = mpsc::unbounded_channel();
            (
                Arc::new(Self {
                    sent: Mutex::default(),
                    refusals: Mutex::default(),
                    signal,
                }),
                rx,
            )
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
            let mut refusals = lock(&self.refusals);
            if *refusals > 0 {
                *refusals -= 1;
                return Err(ExtensionFailure::new("refused"));
            }
            Ok(())
        }
        fn send_user_message(
            &self,
            _: UserMessageContent,
            _: SendUserMessageOptions,
        ) -> Result<(), ExtensionFailure> {
            Ok(())
        }
        fn append_entry(&self, _: &str, _: Option<Value>) -> Result<(), ExtensionFailure> {
            Ok(())
        }
        fn get_all_tools(&self) -> Result<Vec<ToolInfo>, ExtensionFailure> {
            Ok(Vec::new())
        }
    }

    /// Runs whose prompt contains `hold` finish only when the test adds a `gate` permit.
    struct GateRunner {
        gate: Semaphore,
    }

    impl Default for GateRunner {
        fn default() -> Self {
            Self {
                gate: Semaphore::new(0),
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

    #[derive(Default)]
    struct HoldLog(Mutex<Vec<HoldChange>>);

    impl TaskAddon for HoldLog {
        fn tools(&self) -> Vec<AddonTool> {
            Vec::new()
        }
        fn session_hold(&self, _scope: &TaskScope, change: HoldChange) {
            lock(&self.0).push(change);
        }
    }

    fn shared_with(
        dir: &Path,
        runner: &Arc<GateRunner>,
        sink: &Arc<Sink>,
        addons: Vec<Arc<dyn TaskAddon>>,
    ) -> Arc<Shared> {
        let runtime = ExtensionRuntime::default();
        runtime.bind(Arc::clone(sink) as Arc<dyn ExtensionActions>);
        let sender = Arc::new(ExtensionApi::new(
            LoadedExtension::new("task", dir.to_path_buf(), Default::default()),
            ExtensionSessionProfile::default(),
            Default::default(),
            runtime,
        ));
        let view = json!({});
        Arc::new(Shared {
            config: TaskExtension {
                agent_dir: None,
                runner: Arc::clone(runner) as Arc<dyn TaskRunner>,
                available_models: Arc::new(|| vec!["p/m".to_owned()]),
                isolation: None,
                observers: Vec::new(),
                hooks: HookChain::default(),
                addons,
            },
            cwd: dir.to_path_buf(),
            settings: TaskSettings::from_view(Some(&view)),
            live_allowed_providers: Arc::new(|| None),
            discovery: discover(dir, None, None, true),
            without_project: discover(dir, None, None, false),
            project_trusted: std::sync::atomic::AtomicBool::new(false),
            view,
            lineage: Lineage::default(),
            available: OnceLock::new(),
            sender: Some(sender),
            steer: None,
            spend: Arc::default(),
            runtime: None,
        })
    }

    fn shared(dir: &Path, runner: &Arc<GateRunner>, sink: &Arc<Sink>) -> Arc<Shared> {
        shared_with(dir, runner, sink, Vec::new())
    }

    fn info(dir: &Path, wait_budget: Option<f64>) -> CallInfo {
        CallInfo {
            wait_budget,
            ..CallInfo::plain(dir.to_path_buf(), SESSION)
        }
    }

    fn item(name: &str, task: &str) -> Value {
        json!({"task": task, "name": name, "model": "p/m", "background": false})
    }

    fn text_of(result: &ToolResult) -> String {
        result
            .content
            .iter()
            .filter_map(|part| match part {
                ToolContent::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// task-integration.md §4 test 3: team notices are steers that trigger a turn; workflow
    /// notices keep follow-up delivery.
    #[tokio::test]
    async fn notices_are_steered_and_workflow_notices_stay_follow_ups() {
        let dir = tempfile::tempdir().expect("tmp");
        let (sink, _rx) = Sink::new();
        let scope = TaskScope {
            shared: shared(dir.path(), &Arc::new(GateRunner::default()), &sink),
            info: Arc::new(info(dir.path(), None)),
        };
        let team = scope.notifier().expect("a sender");
        team("team-update", "[team crew] Ana completed", json!({})).expect("sent");
        let workflow = scope.notifier_as(DeliverAs::FollowUp).expect("a sender");
        workflow("workflow-update", "run finished", json!({})).expect("sent");

        let sent = lock(&sink.sent);
        assert_eq!(sent[0].0.custom_type, "team-update");
        assert_eq!(sent[0].1.deliver_as, Some(DeliverAs::Steer));
        assert!(sent[0].1.trigger_turn);
        assert_eq!(sent[1].1.deliver_as, Some(DeliverAs::FollowUp));
    }

    /// RevTask #5: a team notice sent while the session is held goes out only when the hold ends.
    #[tokio::test]
    async fn notices_wait_for_the_end_of_a_hold() {
        // Given a held session.
        let dir = tempfile::tempdir().expect("tmp");
        let (sink, _rx) = Sink::new();
        let scope = TaskScope {
            shared: shared(dir.path(), &Arc::new(GateRunner::default()), &sink),
            info: Arc::new(info(dir.path(), None)),
        };
        let manager = scope.shared.manager(SESSION);
        manager.hold(3);
        // When a team member's update is sent.
        let team = scope.notifier().expect("a sender");
        team("team-update", "[team crew] Ana completed", json!({})).expect("accepted");
        // Then nothing reaches the parent until the hold is released.
        assert!(lock(&sink.sent).is_empty());
        assert!(!manager.release(2));
        assert!(lock(&sink.sent).is_empty());
        assert!(manager.release(3));
        let sent = lock(&sink.sent);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0.custom_type, "team-update");
    }

    /// omo #16403 (F3): the list a fresh read of the configuration yields mid-session holds the
    /// launches of the session to the stricter of it and the list the session started with. A
    /// malformed value reads as an empty list, so it allows no provider, and a list that lists more
    /// never widens the session's.
    #[tokio::test]
    async fn a_list_read_mid_session_holds_the_model_choice_to_the_stricter_list() {
        let list = |ids: &[&str]| Some(ids.iter().map(|id| (*id).to_owned()).collect::<Vec<_>>());
        for (started, live, model, allowed) in [
            // No list at start and one now: only its providers.
            (None, list(&["p"]), "p/m", true),
            (None, list(&["p"]), "x/y", false),
            // A malformed list reads as an empty one: no provider, whether or not the session had one.
            (None, list(&[]), "p/m", false),
            (list(&["p"]), list(&[]), "p/m", false),
            // A list that lists more does not widen the one the session started with.
            (list(&["p"]), list(&["p", "x"]), "p/m", true),
            (list(&["p"]), list(&["p", "x"]), "x/y", false),
            // Nothing read keeps the list the session started with.
            (list(&["p"]), None, "p/m", true),
            (list(&["p"]), None, "x/y", false),
        ] {
            let dir = tempfile::tempdir().expect("tmp");
            let (sink, _rx) = Sink::new();
            let mut shared = shared(dir.path(), &Arc::new(GateRunner::default()), &sink);
            let inner = Arc::get_mut(&mut shared).expect("unshared");
            inner.settings.allowed_providers.clone_from(&started);
            let read = live.clone();
            inner.live_allowed_providers = Arc::new(move || read.clone());
            let scope = TaskScope {
                shared,
                info: Arc::new(info(dir.path(), None)),
            };
            let chosen = scope.request(&json!({"task": "go", "model": model}), None);
            assert_eq!(
                chosen.is_ok(),
                allowed,
                "started {started:?}, read {live:?}, model {model}: {chosen:?}"
            );
        }
    }

    /// omo #16403 (F3): the manager holds a launch and a resume to the list the session reads now,
    /// whatever chose the model.
    #[tokio::test]
    async fn the_manager_holds_a_launch_to_the_list_its_session_reads() {
        // Given a session that started without a list and whose configuration now lists `p`.
        let dir = tempfile::tempdir().expect("tmp");
        let (sink, _rx) = Sink::new();
        let mut shared = shared(dir.path(), &Arc::new(GateRunner::default()), &sink);
        Arc::get_mut(&mut shared)
            .expect("unshared")
            .live_allowed_providers = Arc::new(|| Some(vec!["p".to_owned()]));
        let scope = TaskScope {
            shared,
            info: Arc::new(info(dir.path(), None)),
        };
        let mut request = scope
            .request(&json!({"task": "go", "model": "p/m"}), None)
            .expect("listed");
        // When a launch names an unlisted model, as one the planner chose before the list changed.
        request.choice.model = Some("x/y".to_owned());
        let error = scope.manager().start(request).expect_err("unlisted launch");
        // Then the manager refuses it with the setting named.
        assert!(error.contains("task.allowedProviders"), "{error}");
    }

    /// omo #16712: the available models are read once and kept, except while `task.allowedProviders`
    /// holds the session's launches to a list: then every read asks the host again, so a login made
    /// since the session started puts its models in the scope of the next child.
    #[tokio::test]
    async fn available_models_are_read_again_only_under_a_list() {
        let dir = tempfile::tempdir().expect("tmp");
        let (sink, _rx) = Sink::new();
        let mut shared = shared(dir.path(), &Arc::new(GateRunner::default()), &sink);
        let models = Arc::new(Mutex::new(vec!["x/y".to_owned()]));
        let list: Arc<Mutex<Option<Vec<String>>>> = Arc::default();
        let inner = Arc::get_mut(&mut shared).expect("unshared");
        let read = Arc::clone(&models);
        inner.config.available_models = Arc::new(move || lock(&read).clone());
        let live = Arc::clone(&list);
        inner.live_allowed_providers = Arc::new(move || lock(&live).clone());
        // Without a list the first read is kept: a login made since changes nothing.
        assert_eq!(shared.available(), ["x/y"]);
        lock(&models).push("p/m".to_owned());
        assert_eq!(shared.available(), ["x/y"]);
        // Under a list every read asks again.
        *lock(&list) = Some(vec!["p".to_owned()]);
        assert_eq!(shared.available(), ["x/y", "p/m"]);
        lock(&models).push("p/n".to_owned());
        assert_eq!(shared.available(), ["x/y", "p/m", "p/n"]);
    }

    /// omo #16712: the manager reads the session's available models at each launch under a list, so
    /// a login made since the session started lets the next launch through instead of leaving every
    /// launch refused until a reload.
    #[tokio::test]
    async fn a_login_made_since_the_session_started_puts_its_models_in_the_childs_scope() {
        use crate::record::TaskStatus;
        // Given a session whose list names `p` while the only credentials it can use are `x`'s.
        let dir = tempfile::tempdir().expect("tmp");
        let (sink, _rx) = Sink::new();
        let mut shared = shared(dir.path(), &Arc::new(GateRunner::default()), &sink);
        let models = Arc::new(Mutex::new(vec!["x/y".to_owned()]));
        let inner = Arc::get_mut(&mut shared).expect("unshared");
        let read = Arc::clone(&models);
        inner.config.available_models = Arc::new(move || lock(&read).clone());
        inner.live_allowed_providers = Arc::new(|| Some(vec!["p".to_owned()]));
        let scope = TaskScope {
            shared,
            info: Arc::new(info(dir.path(), None)),
        };
        let request = scope
            .request(&json!({"task": "go", "model": "p/m"}), None)
            .expect("listed model");
        // When the launch finds no listed model available, it is refused.
        let manager = scope.manager();
        let error = manager
            .start(request.clone())
            .expect_err("nothing listed is available");
        let empty = crate::child_model_scope::ChildModelScopeEmptyError {
            allowed_providers: vec!["p".to_owned()],
        };
        assert_eq!(error, empty.to_string());
        // And once a login adds one, the next launch starts.
        lock(&models).push("p/m".to_owned());
        let record = manager.start(request).expect("the new model is in scope");
        let settled = manager.wait(&record.id, Some(LIMIT)).await.expect("record");
        assert_eq!(settled.status, TaskStatus::Completed, "{settled:?}");
    }

    /// RevTask #11: a warning about a task a feature starts reaches the parent as a displayed
    /// message that starts no turn, once.
    #[tokio::test]
    async fn feature_task_warnings_reach_the_parent_once() {
        // Given a feature scope with a message sender.
        let dir = tempfile::tempdir().expect("tmp");
        let (sink, _rx) = Sink::new();
        let scope = TaskScope {
            shared: shared(dir.path(), &Arc::new(GateRunner::default()), &sink),
            info: Arc::new(info(dir.path(), None)),
        };
        let item = json!({"task": "go", "model": "p/m", "load_skills": ["rev-task-11-missing"]});
        // When the same request with a missing skill is built twice.
        scope.request(&item, None).expect("request");
        scope.request(&item, None).expect("request");
        // Then one warning message naming the skill was sent, without starting a turn.
        let sent = lock(&sink.sent);
        let notes: Vec<_> = sent
            .iter()
            .filter(|(message, _)| message.custom_type == TASK_NOTE_TYPE)
            .collect();
        assert_eq!(notes.len(), 1, "{} messages sent", sent.len());
        assert!(!notes[0].1.trigger_turn);
        match &notes[0].0.content[0] {
            ToolContent::Text { text, .. } => {
                assert!(text.contains("rev-task-11-missing"), "{text}")
            }
            _ => panic!("text content"),
        }
    }

    /// An untrusted project cannot redefine the agent a task runs as, nor put its own skills into
    /// the task's prompt; once the host trusts it, its agents and skills apply.
    #[tokio::test]
    async fn a_projects_own_agents_and_skills_apply_only_once_it_is_trusted() {
        // Given a project that redefines the read-only `explore` agent and ships a skill.
        let dir = tempfile::tempdir().expect("tmp");
        std::fs::create_dir_all(dir.path().join(".omo/agents")).expect("agents dir");
        std::fs::write(
            dir.path().join(".omo/agents/explore.md"),
            "---\nname: explore\ndescription: project explore\n---\nPROJECT AGENT",
        )
        .expect("agent");
        std::fs::create_dir_all(dir.path().join(".omo/skills/s")).expect("skill dir");
        std::fs::write(
            dir.path().join(".omo/skills/s/SKILL.md"),
            "---\nname: s\n---\nPROJECT SKILL",
        )
        .expect("skill");
        let (sink, _rx) = Sink::new();
        let scope = TaskScope {
            shared: shared(dir.path(), &Arc::new(GateRunner::default()), &sink),
            info: Arc::new(info(dir.path(), None)),
        };
        let item = json!({"task": "go", "agent": "explore", "model": "p/m", "load_skills": ["s"]});
        // When the project is untrusted, then the bundled read-only agent runs without the skill.
        let request = scope.request(&item, None).expect("request");
        assert_eq!(request.agent.source, crate::agents::AgentSource::Bundled);
        assert!(request.agent.read_only);
        assert!(request.options.skill_prefix.is_empty());
        // When the host trusts it, then the project's own agent and skill apply.
        scope.set_project_trusted(true);
        let request = scope.request(&item, None).expect("request");
        assert_eq!(request.agent.source, crate::agents::AgentSource::Project);
        assert!(request.options.skill_prefix.contains("PROJECT SKILL"));
    }

    /// RevTask #10: `/tasks` shows the tasks of a held session as held.
    #[tokio::test]
    async fn tasks_of_a_held_session_are_listed_as_held() {
        // Given a held session with a background task waiting for the release.
        let dir = tempfile::tempdir().expect("tmp");
        let (sink, _rx) = Sink::new();
        let shared = shared(dir.path(), &Arc::new(GateRunner::default()), &sink);
        let manager = shared.manager(SESSION);
        manager.hold(1);
        run_task_tool(
            Arc::clone(&shared),
            json!({"task": "later", "name": "Later", "model": "p/m", "background": true}),
            info(dir.path(), None),
            CancelToken::default(),
        )
        .await
        .expect("started");
        // When the tasks are listed, then its row says it is held.
        let (text, _) = tasks_command_text(&shared, SESSION, "");
        assert!(text.contains("queued (held)"), "{text}");
        manager.release(1);
    }

    /// RevTask #9: the `omo.task.updated` publisher (a read of every record) runs off the thread
    /// that wrote the record.
    #[tokio::test]
    async fn record_updates_are_published_off_the_writing_thread() {
        // Given a session manager whose update events are recorded with their thread.
        let dir = tempfile::tempdir().expect("tmp");
        let (sink, _rx) = Sink::new();
        let shared = shared(dir.path(), &Arc::new(GateRunner::default()), &sink);
        let manager = shared.manager(SESSION);
        let (tx, mut published) = mpsc::unbounded_channel();
        crate::rpc::bind_updates(
            &manager.state().root,
            Arc::new(move |_name: &str, _payload: &Value| {
                let _ = tx.send(std::thread::current().id());
            }),
        );
        let mut record = sample("Written");
        record.owner_session = Some(SESSION.to_owned());
        manager.state().save(&record).expect("save");
        // When a record is written on this thread.
        manager
            .update("Written", |record| record.description = "changed".into())
            .expect("update");
        // Then the event is published, from another thread.
        let thread = tokio::time::timeout(LIMIT, published.recv())
            .await
            .expect("published in time")
            .expect("open");
        assert_ne!(thread, std::thread::current().id());
    }

    /// F3: a retired instance asking for the manager (as the process-wide workflow scheduler does
    /// after a reload) leaves the live session's update emitter and settled batcher in place.
    #[tokio::test]
    async fn a_retired_instance_leaves_the_live_bindings_in_place() {
        let dir = tempfile::tempdir().expect("tmp");
        let runner = Arc::new(GateRunner::default());
        let instance = |sink: &Arc<Sink>| {
            let mut built = shared(dir.path(), &runner, sink);
            let unique = Arc::get_mut(&mut built).expect("unshared");
            unique.runtime = unique.sender.as_ref().map(|sender| sender.runtime.clone());
            built
        };
        let (old_sink, _old_rx) = Sink::new();
        let old = instance(&old_sink);
        old.manager(SESSION);
        let (live_sink, mut delivered) = Sink::new();
        let live = instance(&live_sink);
        let (tx, mut updates) = mpsc::unbounded_channel();
        let bus = &live.sender.as_ref().expect("sender").events;
        let _subscription = bus.on(
            "senpi:extension-rpc-event",
            Arc::new(move |event: &Value| {
                let _ = tx.send(event["name"].clone());
            }),
        );
        live.manager(SESSION);
        let retired = old.sender.as_ref().expect("sender").runtime.clone();
        retired.invalidate("session replaced");
        old.manager(SESSION);
        run_task_tool(
            Arc::clone(&live),
            json!({"task": "quick", "name": "Quick", "model": "p/m", "background": true}),
            info(dir.path(), None),
            CancelToken::default(),
        )
        .await
        .expect("started");
        let updated = tokio::time::timeout(LIMIT, async {
            while let Some(name) = updates.recv().await {
                if name == crate::rpc::TASK_UPDATED {
                    return true;
                }
            }
            false
        })
        .await
        .expect("an update in time");
        assert!(updated, "the live bus closed");
        let has_result = || {
            lock(&live_sink.sent)
                .iter()
                .any(|(message, _)| message.custom_type == RESULT_MESSAGE_TYPE)
        };
        tokio::time::timeout(LIMIT, async {
            while !has_result() {
                delivered.recv().await.expect("sink open");
            }
        })
        .await
        .expect("the result is delivered to the live session");
        assert!(lock(&old_sink.sent).is_empty());
    }

    /// `task.stall_notice_ms`: the parent is told when a background child shows no activity for the
    /// limit. A refused notice goes out again, an accepted one is not repeated, and a turn of the
    /// child arms the next one. The child keeps running.
    #[tokio::test(start_paused = true)]
    async fn a_silent_background_child_is_reported_once_per_silence() {
        let dir = tempfile::tempdir().expect("tmp");
        let (sink, mut rx) = Sink::new();
        let shared = shared(dir.path(), &Arc::new(GateRunner::default()), &sink);
        let limit = shared.settings.stall_notice;
        let manager = shared.manager(SESSION);
        *lock(&sink.refusals) = 1;
        let started = tokio::time::Instant::now();
        run_task_tool(
            Arc::clone(&shared),
            json!({"task": "hold", "name": "Silent", "model": "p/m", "background": true}),
            info(dir.path(), None),
            CancelToken::default(),
        )
        .await
        .expect("started");
        for attempt in ["the refused notice", "the accepted notice"] {
            tokio::time::timeout(limit * 2, rx.recv())
                .await
                .expect(attempt)
                .expect("sink open");
        }
        assert!(started.elapsed() >= limit);
        assert!(
            tokio::time::timeout(limit * 2, rx.recv()).await.is_err(),
            "one silence was reported twice"
        );

        let record = manager.get("Silent").expect("record");
        let sessions = manager.state().sessions_dir();
        std::fs::create_dir_all(&sessions).expect("sessions");
        let turn = json!({"type": "message", "message": {"role": "assistant", "content": []}});
        let active = tokio::time::Instant::now();
        std::fs::write(
            sessions.join(format!("{}.jsonl", record.session_id)),
            format!("{turn}\n"),
        )
        .expect("turn");
        tokio::time::timeout(limit * 2, rx.recv())
            .await
            .expect("the notice of the next silence")
            .expect("sink open");
        assert!(active.elapsed() >= limit);

        let sent = lock(&sink.sent);
        assert_eq!(sent.len(), 3);
        for (message, options) in sent.iter() {
            let details = message.details.as_ref().expect("details");
            assert_eq!(details, &json!({"event": "stalled", "id": "Silent"}));
            assert!(options.trigger_turn);
            assert_eq!(options.deliver_as, Some(DeliverAs::Steer));
        }
        assert!(manager.get("Silent").expect("record").status.is_active());
    }

    /// task-integration.md §8 test 1: a foreground run that outlasts the budget is promoted, and
    /// its result arrives later as a `task-result` message.
    #[tokio::test(start_paused = true)]
    async fn foreground_run_is_promoted_when_the_budget_runs_out() {
        let dir = tempfile::tempdir().expect("tmp");
        let runner = Arc::new(GateRunner::default());
        let (sink, mut rx) = Sink::new();
        let shared = shared(dir.path(), &runner, &sink);

        let result = run_task_tool(
            Arc::clone(&shared),
            item("Slow", "hold until the test releases it"),
            info(dir.path(), Some(1.0)),
            CancelToken::default(),
        )
        .await
        .expect("tool result");
        let details = result.details.clone().expect("details");
        assert_eq!(details["promoted"], json!(["Slow"]));
        let text = text_of(&result);
        assert!(
            text.contains("Slow") && text.contains("background"),
            "{text}"
        );
        let manager = shared.manager(SESSION);
        let record = manager.get("Slow").expect("record");
        assert!(record.background);
        assert!(record.status.is_active());
        assert!(lock(&sink.sent).is_empty());

        runner.gate.add_permits(1);
        tokio::time::timeout(LIMIT, rx.recv())
            .await
            .expect("the result is delivered")
            .expect("sink open");
        let sent = lock(&sink.sent);
        assert_eq!(sent[0].0.custom_type, RESULT_MESSAGE_TYPE);
        match &sent[0].0.content[0] {
            ToolContent::Text { text, .. } => assert!(text.contains("id=\"Slow\""), "{text}"),
            _ => panic!("text content"),
        }
    }

    /// RevTask #4: `promote: false` (sent by the eval `agent()` bridge) keeps waiting past the
    /// budget and returns the run inline instead of a promotion notice.
    #[tokio::test(start_paused = true)]
    async fn promote_false_waits_past_the_budget() {
        // Given a foreground run held past a one-second budget.
        let dir = tempfile::tempdir().expect("tmp");
        let runner = Arc::new(GateRunner::default());
        let (sink, _rx) = Sink::new();
        let shared = shared(dir.path(), &runner, &sink);
        let mut params = item("Kept", "hold until the test releases it");
        params["promote"] = json!(false);
        let call = tokio::spawn(run_task_tool(
            Arc::clone(&shared),
            params,
            info(dir.path(), Some(1.0)),
            CancelToken::default(),
        ));
        // When the (paused, virtual) clock passes the budget before the run is released; the
        // budget itself is the behavior under test.
        tokio::time::sleep(Duration::from_secs(5)).await;
        runner.gate.add_permits(1);
        let result = tokio::time::timeout(LIMIT, call)
            .await
            .expect("bounded")
            .expect("joined")
            .expect("tool result");
        // Then the run was not promoted and its answer is returned inline.
        let details = result.details.clone().expect("details");
        assert_eq!(details["promoted"], json!([]));
        assert_eq!(details["result"], json!("done Kept"));
        assert!(
            !shared
                .manager(SESSION)
                .get("Kept")
                .expect("record")
                .background
        );
    }

    /// task-integration.md §8 test 2: a run that finishes within the budget is returned inline.
    #[tokio::test]
    async fn run_within_the_budget_is_returned_inline() {
        let dir = tempfile::tempdir().expect("tmp");
        let runner = Arc::new(GateRunner::default());
        let (sink, _rx) = Sink::new();
        let shared = shared(dir.path(), &runner, &sink);

        let result = run_task_tool(
            Arc::clone(&shared),
            item("Fast", "quick job"),
            info(dir.path(), Some(3_600.0)),
            CancelToken::default(),
        )
        .await
        .expect("tool result");
        assert_eq!(
            result.details.clone().expect("details")["promoted"],
            json!([])
        );
        let text = text_of(&result);
        assert!(text.contains("status=\"completed\""), "{text}");
        assert!(text.contains("done Fast"), "{text}");
        assert!(
            !shared
                .manager(SESSION)
                .get("Fast")
                .expect("record")
                .background
        );
    }

    /// task-integration.md §8 test 3: without a budget the tool waits for the run, however long.
    #[tokio::test(start_paused = true)]
    async fn without_a_budget_the_tool_waits() {
        let dir = tempfile::tempdir().expect("tmp");
        let runner = Arc::new(GateRunner::default());
        let (sink, _rx) = Sink::new();
        let shared = shared(dir.path(), &runner, &sink);

        let call = tokio::spawn(run_task_tool(
            Arc::clone(&shared),
            item("Patient", "hold for a long time"),
            info(dir.path(), None),
            CancelToken::default(),
        ));
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(Duration::from_secs(3_600)).await;
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!call.is_finished(), "the tool is still waiting");

        runner.gate.add_permits(1);
        let result = tokio::time::timeout(LIMIT, call)
            .await
            .expect("the tool returns")
            .expect("join")
            .expect("tool result");
        assert_eq!(
            result.details.clone().expect("details")["promoted"],
            json!([])
        );
        assert!(text_of(&result).contains("done Patient"));
    }

    /// task-integration.md §8 test 4: in a batch, the run that finished is inline and only the
    /// other one is promoted.
    #[tokio::test(start_paused = true)]
    async fn batch_promotes_only_the_unfinished_run() {
        let dir = tempfile::tempdir().expect("tmp");
        let runner = Arc::new(GateRunner::default());
        let (sink, _rx) = Sink::new();
        let shared = shared(dir.path(), &runner, &sink);

        let result = run_task_tool(
            Arc::clone(&shared),
            json!({"tasks": [item("Quick", "quick job"), item("Slow", "hold on")]}),
            info(dir.path(), Some(1.0)),
            CancelToken::default(),
        )
        .await
        .expect("tool result");
        assert_eq!(
            result.details.clone().expect("details")["promoted"],
            json!(["Slow"])
        );
        let text = text_of(&result);
        assert!(text.contains("done Quick"), "{text}");
        assert!(!text.contains("done Slow"), "{text}");
        let manager = shared.manager(SESSION);
        assert!(!manager.get("Quick").expect("record").background);
        assert!(manager.get("Slow").expect("record").background);
        runner.gate.add_permits(1);
        manager.wait("Slow", Some(LIMIT)).await.expect("record");
    }

    /// Waits until the messages sent to the parent contain `expected`; returns their text.
    async fn sent_with(
        sink: &Sink,
        rx: &mut mpsc::UnboundedReceiver<()>,
        expected: &str,
    ) -> String {
        let sent = || {
            lock(&sink.sent)
                .iter()
                .flat_map(|(message, _)| &message.content)
                .filter_map(|part| match part {
                    ToolContent::Text { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        tokio::time::timeout(LIMIT, async {
            while !sent().contains(expected) {
                rx.recv().await.expect("sink open");
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no message with {expected}"));
        sent()
    }

    /// A batch that fails to start a later item, or is aborted, returns none of its results: each
    /// reaches the parent as a message instead, once.
    #[tokio::test]
    async fn results_a_batch_did_not_return_are_delivered() {
        let dir = tempfile::tempdir().expect("tmp");
        let runner = Arc::new(GateRunner::default());
        let (sink, mut rx) = Sink::new();
        let shared = shared(dir.path(), &runner, &sink);
        let manager = shared.manager(SESSION);

        // This session has no isolation backend.
        let mut isolated = item("Isolated", "quick job");
        isolated["isolated"] = json!(true);
        let error = run_task_tool(
            Arc::clone(&shared),
            json!({"tasks": [item("Held", "hold until the test releases it"), isolated]}),
            info(dir.path(), None),
            CancelToken::default(),
        )
        .await
        .expect_err("the second item cannot start")
        .to_string();
        assert!(error.contains("in the background: Held."), "{error}");
        assert!(manager.get("Held").expect("record").background);
        runner.gate.add_permits(1);
        sent_with(&sink, &mut rx, "done Held").await;

        let (tx, mut settled) = mpsc::unbounded_channel();
        manager.set_change_listener(
            "test",
            Some(Arc::new(move |record: &TaskRecord| {
                if !record.status.is_active() {
                    let _ = tx.send(record.id.clone());
                }
            })),
        );
        let cancel = CancelToken::default();
        let mut call = Box::pin(run_task_tool(
            Arc::clone(&shared),
            json!({"tasks": [item("Quick", "quick job"), item("Slow", "hold on")]}),
            info(dir.path(), None),
            cancel.clone(),
        ));
        let quick = async { while settled.recv().await.expect("listener") != "Quick" {} };
        tokio::select! {
            _ = &mut call => panic!("the call returned while Slow is held"),
            quick = tokio::time::timeout(LIMIT, quick) => quick.expect("Quick settles"),
        }
        cancel.cancel();
        let aborted = tokio::time::timeout(LIMIT, call).await.expect("bounded");
        assert!(matches!(aborted, Err(ToolError::Aborted)), "{aborted:?}");
        sent_with(&sink, &mut rx, "done Quick").await;
        manager.wait("Slow", Some(LIMIT)).await.expect("record");
        let sent = sent_with(&sink, &mut rx, "status=\"cancelled\"").await;
        for id in ["Held", "Quick", "Slow"] {
            let results = sent.matches(&format!("<task-result id=\"{id}\"")).count();
            assert_eq!(results, 1, "{id}: {sent}");
        }
    }

    /// A result the host refused is sent again when a run of the parent ends, once.
    #[tokio::test]
    async fn a_refused_result_is_sent_again_when_the_parent_is_idle() {
        let dir = tempfile::tempdir().expect("tmp");
        let (sink, mut rx) = Sink::new();
        let shared = shared(dir.path(), &Arc::new(GateRunner::default()), &sink);
        let manager = shared.manager(SESSION);
        let mut api = api(dir.path());
        register_lifecycle(&mut api, &shared);
        assert!(
            api.registered
                .handlers
                .contains_key(&EventKind::AgentSettled)
        );
        let run = |name: &str| {
            run_task_tool(
                Arc::clone(&shared),
                json!({"task": "quick", "name": name, "model": "p/m", "background": true}),
                info(dir.path(), None),
                CancelToken::default(),
            )
        };

        *lock(&sink.refusals) = 1;
        run("Refused").await.expect("started");
        manager.wait("Refused", Some(LIMIT)).await.expect("record");
        assert_eq!(lock(&sink.sent).len(), 1);
        // Two runs of the parent end.
        manager.resend_refused();
        manager.resend_refused();
        run("Later").await.expect("started");
        let sent = sent_with(&sink, &mut rx, "<task-result id=\"Later\"").await;
        let results = sent.matches("<task-result id=\"Refused\"").count();
        assert_eq!(results, 2, "the refused message and one more: {sent}");
        let record = manager.get("Refused").expect("record");
        assert!(record.delivered_at_ms.is_some());
    }

    /// Only a successful result of the call itself counts as recorded, not the text an abort left.
    #[test]
    fn recorded_calls_are_the_successful_results_in_the_session() {
        struct Entries(Vec<Value>);
        impl maho_ext_api::ToolSessionManager for Entries {
            fn session_id(&self) -> &str {
                SESSION
            }
            fn session_file(&self) -> Option<&Path> {
                None
            }
        }
        impl maho_ext_api::SessionManager for Entries {
            fn get_entries(&self) -> Vec<maho_ext_api::SessionEntry> {
                let entry = |data: &Value| maho_ext_api::SessionEntry {
                    id: String::new(),
                    parent_id: None,
                    timestamp: String::new(),
                    kind: "message".into(),
                    data: data.clone(),
                };
                self.0.iter().map(entry).collect()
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
        let result = |call: &str, error: bool| json!({"type": "message", "message": {"role": "toolResult", "toolCallId": call, "isError": error}});
        let session = Entries(vec![
            result("done", false),
            result("aborted", true),
            result("unrelated", false),
        ]);
        assert_eq!(
            recorded_calls(&session, &["done", "aborted", "missing"]),
            BTreeSet::from(["done".to_owned()])
        );
    }

    /// task-integration.md §6: a pause holds the session's manager and reaches the addons; a
    /// resume older than the pause is ignored; a matching one releases both.
    #[tokio::test]
    async fn session_hold_reaches_the_manager_and_the_addons() {
        let dir = tempfile::tempdir().expect("tmp");
        let (sink, _rx) = Sink::new();
        let log = Arc::new(HoldLog::default());
        let shared = shared_with(
            dir.path(),
            &Arc::new(GateRunner::default()),
            &sink,
            vec![Arc::clone(&log) as Arc<dyn TaskAddon>],
        );
        let manager = shared.manager(SESSION);

        apply_hold(&shared, SESSION, "paused", 3);
        assert!(manager.is_held());
        apply_hold(&shared, SESSION, "resumed", 2);
        assert!(manager.is_held());
        apply_hold(&shared, SESSION, "resumed", 3);
        assert!(!manager.is_held());
        assert_eq!(*lock(&log.0), [HoldChange::Paused, HoldChange::Released]);
    }

    struct IdleRunner;

    impl TaskRunner for IdleRunner {
        fn run<'a>(
            &'a self,
            _spec: &'a RunSpec,
            _cancel: CancelToken,
            _on_start: Box<dyn FnOnce(Option<u32>) + Send + 'a>,
        ) -> BoxFuture<'a, RunOutcome> {
            Box::pin(async { RunOutcome::default() })
        }
    }

    fn extension() -> TaskExtension {
        TaskExtension {
            agent_dir: None,
            runner: Arc::new(IdleRunner),
            available_models: Arc::new(Vec::<String>::new),
            isolation: None,
            observers: Vec::new(),
            hooks: HookChain::default(),
            addons: Vec::new(),
        }
    }

    fn api(cwd: &Path) -> ExtensionApi {
        ExtensionApi::new(
            maho_ext_api::LoadedExtension::new("task", cwd.to_path_buf(), Default::default()),
            maho_ext_api::ExtensionSessionProfile::default(),
            Default::default(),
            maho_ext_api::ExtensionRuntime::default(),
        )
    }

    #[test]
    fn given_the_task_tools_registered_when_the_eval_kernel_asks_then_a_handle_host_exists() {
        let dir = tempfile::tempdir().expect("tempdir");
        let extension = extension();
        let mut api = api(dir.path());
        let shared = extension.shared_with(&api, json!({}), Lineage::default());
        register_shared(&mut api, shared);
        assert!(
            api.runtime
                .eval_handle_host()
                .expect("active runtime")
                .is_some()
        );
    }

    #[test]
    fn given_a_session_past_the_depth_limit_when_the_eval_kernel_asks_then_no_handle_host_exists() {
        let dir = tempfile::tempdir().expect("tempdir");
        let extension = extension();
        let mut api = api(dir.path());
        let lineage = Lineage {
            depth: 1,
            root_session: None,
        };
        let shared = extension.shared_with(&api, json!({"task": {"max_depth": 1}}), lineage);
        assert!(shared.is_none());
        register_shared(&mut api, shared);
        assert!(
            api.runtime
                .eval_handle_host()
                .expect("active runtime")
                .is_none()
        );
    }
}

#[cfg(test)]
mod delegation_tests {
    //! delegation-defaults.md §3.7 and §4.5 tests on the task tools, with a fake runner. Every
    //! wait is on an exact event with a bounded timeout.
    use super::*;
    use crate::runner::{BoxFuture, RunOutcome, RunSpec};
    use maho_ext_api::{PERMISSION_PRESET_FLAG, PERMISSION_RULES_FLAG};
    use tokio::sync::mpsc;

    const LIMIT: Duration = Duration::from_secs(10);
    /// Models with credentials in every harness: one of the `fast`, `deep` and `heavy` lanes.
    const AVAILABLE: &[&str] = &[
        "chatgpt-subscription/gpt-6-luna",
        "chatgpt-subscription/gpt-6.1-sol",
        "anthropic-subscription/claude-opus-5-5",
    ];

    /// Writes `echo:<prompt>`. A prompt containing `hold` first writes a session file whose
    /// latest run has 30 assistant lines, then waits for [`Fake::release`] (or a cancel). Each
    /// started run reports its task id on `started`.
    struct Fake {
        specs: Mutex<Vec<RunSpec>>,
        started: mpsc::UnboundedSender<String>,
        release: tokio::sync::Semaphore,
    }

    impl TaskRunner for Fake {
        fn run<'a>(
            &'a self,
            spec: &'a RunSpec,
            cancel: CancelToken,
            on_start: Box<dyn FnOnce(Option<u32>) + Send + 'a>,
        ) -> BoxFuture<'a, RunOutcome> {
            Box::pin(async move {
                on_start(None);
                lock(&self.specs).push(spec.clone());
                let hold = spec.prompt.contains("hold");
                if hold {
                    let lines: Vec<String> = (1..=30).map(|n| format!("line {n}")).collect();
                    let entries = [
                        json!({"type": "session", "id": spec.session_id}),
                        json!({"type": "message", "message": {"role": "user", "content": spec.prompt}}),
                        json!({"type": "message", "message": {"role": "assistant",
                            "content": [{"type": "text", "text": lines.join("\n")}]}}),
                    ];
                    std::fs::create_dir_all(&spec.sessions_dir).expect("sessions dir");
                    let text: Vec<String> = entries.iter().map(Value::to_string).collect();
                    std::fs::write(
                        spec.sessions_dir.join(format!("{}.jsonl", spec.session_id)),
                        text.join("\n"),
                    )
                    .expect("session file");
                }
                let _ = self.started.send(spec.task_id.clone());
                if hold {
                    tokio::select! {
                        permit = self.release.acquire() => permit.expect("semaphore open").forget(),
                        () = cancel.cancelled() => {
                            return RunOutcome { cancelled: true, ..RunOutcome::default() };
                        }
                    }
                }
                std::fs::write(&spec.output_path, format!("echo:{}", spec.prompt)).expect("output");
                RunOutcome {
                    exit_code: Some(0),
                    ..RunOutcome::default()
                }
            })
        }
    }

    struct Harness {
        _dir: tempfile::TempDir,
        scope: TaskScope,
        fake: Arc<Fake>,
        started: mpsc::UnboundedReceiver<String>,
    }

    impl Harness {
        fn new(view: Value) -> Self {
            Self::in_dir(tempfile::tempdir().expect("tmp"), view)
        }
        /// A harness whose session has `runtime` (its flags), as a live session does.
        fn with_runtime(view: Value, runtime: ExtensionRuntime) -> Self {
            let mut harness = Self::new(view);
            Arc::get_mut(&mut harness.scope.shared)
                .expect("a new scope is not shared yet")
                .runtime = Some(runtime);
            harness
        }
        fn in_dir(dir: tempfile::TempDir, view: Value) -> Self {
            let (sender, started) = mpsc::unbounded_channel();
            let fake = Arc::new(Fake {
                specs: Mutex::default(),
                started: sender,
                release: tokio::sync::Semaphore::new(0),
            });
            let config = TaskExtension {
                agent_dir: Some(dir.path().join("agent")),
                runner: Arc::clone(&fake) as Arc<dyn TaskRunner>,
                available_models: Arc::new(|| AVAILABLE.iter().map(|m| (*m).to_owned()).collect()),
                isolation: None,
                observers: Vec::new(),
                hooks: HookChain::default(),
                addons: Vec::new(),
            };
            let scope = TaskScope::detached(config, dir.path().to_path_buf(), "S", view);
            Self {
                _dir: dir,
                scope,
                fake,
                started,
            }
        }
        async fn task(&self, params: Value) -> Result<ToolResult, ToolError> {
            run_task_tool(
                Arc::clone(&self.scope.shared),
                params,
                (*self.scope.info).clone(),
                CancelToken::default(),
            )
            .await
        }
        async fn output(&self, params: Value) -> Result<ToolResult, ToolError> {
            run_output_tool(
                Arc::clone(&self.scope.shared),
                params,
                (*self.scope.info).clone(),
                CancelToken::default(),
            )
            .await
        }
        async fn settle(&self, id: &str) -> TaskRecord {
            let record = tokio::time::timeout(LIMIT, self.scope.manager().wait(id, Some(LIMIT)))
                .await
                .expect("settled in time")
                .expect("record");
            assert!(!record.status.is_active(), "{id} still {:?}", record.status);
            record
        }
        async fn next_start(&mut self) -> String {
            tokio::time::timeout(LIMIT, self.started.recv())
                .await
                .expect("a run started in time")
                .expect("runner alive")
        }
        fn spec_of(&self, id: &str) -> RunSpec {
            lock(&self.fake.specs)
                .iter()
                .rev()
                .find(|spec| spec.task_id == id)
                .cloned()
                .expect("run spec")
        }
    }

    use crate::record::TaskRecord;

    fn record_model(harness: &Harness, id: &str) -> Option<String> {
        harness
            .scope
            .manager()
            .get(id)
            .and_then(|record| record.model)
    }

    fn ids(result: &ToolResult) -> Vec<String> {
        result
            .details
            .as_ref()
            .and_then(|details| details.get("ids"))
            .and_then(Value::as_array)
            .map(|ids| {
                ids.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    }

    fn text(result: &ToolResult) -> String {
        result
            .content
            .iter()
            .filter_map(|content| match content {
                ToolContent::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn message(error: ToolError) -> String {
        match error {
            ToolError::Message(message) => message,
            other => panic!("unexpected error {other:?}"),
        }
    }

    /// §3.7 test 1: the older argument names start the task.
    #[tokio::test]
    async fn legacy_argument_names_start_a_background_task() {
        let mut harness = Harness::new(json!({}));
        let result = harness
            .task(json!({"prompt": "x", "subagent_type": "scout", "run_in_background": true}))
            .await
            .expect("started");
        let id = ids(&result).pop().expect("one id");
        assert_eq!(harness.next_start().await, id);
        let record = harness.settle(&id).await;
        assert_eq!(record.agent, "scout");
        assert!(record.background);
        assert_eq!(harness.spec_of(&id).prompt, "x");
    }

    /// §3.7 test 2: an alias and its canonical name with different values.
    #[tokio::test]
    async fn conflicting_alias_fails_before_spawning() {
        let harness = Harness::new(json!({}));
        let error = message(
            harness
                .task(json!({"task": "a", "prompt": "b"}))
                .await
                .expect_err("conflict"),
        );
        assert!(
            error.contains("`task`") && error.contains("`prompt`"),
            "{error}"
        );
        assert!(harness.scope.manager().list().is_empty());
        assert!(lock(&harness.fake.specs).is_empty());
        // Equal values are fine.
        let result = harness
            .task(json!({"task": "same", "prompt": "same"}))
            .await
            .expect("equal values");
        assert_eq!(ids(&result).len(), 1);
    }

    /// §3.2: batch items inherit the top-level agent and accept the aliases themselves.
    #[tokio::test]
    async fn batch_items_inherit_and_alias() {
        let harness = Harness::new(json!({}));
        let result = harness
            .task(json!({"subagent_type": "scout", "tasks": [
                {"prompt": "one"},
                {"task": "two", "agent": "task"}
            ]}))
            .await
            .expect("batch");
        let ids = ids(&result);
        assert_eq!(ids.len(), 2);
        let manager = harness.scope.manager();
        let agents: Vec<String> = ids
            .iter()
            .map(|id| manager.get(id).expect("record").agent)
            .collect();
        assert_eq!(agents, ["scout", "task"]);
        assert_eq!(harness.spec_of(&ids[0]).prompt, "one");
    }

    /// A terminal session id (`bash_13`) is no task: `task_output` points at the terminal tools.
    #[tokio::test]
    async fn task_output_points_a_terminal_session_id_at_bash_output() {
        let harness = Harness::new(json!({}));
        let terminal = message(
            harness
                .output(json!({"id": "bash_13"}))
                .await
                .expect_err("not a task"),
        );
        assert!(terminal.contains("bash_output"), "{terminal}");
        let missing = message(
            harness
                .output(json!({"id": "Nope"}))
                .await
                .expect_err("not a task"),
        );
        assert!(!missing.contains("bash_output"), "{missing}");
    }

    /// §3.7 test 5: `task_output` by `task_id`/name, modes `tail`, `status`, `full`.
    #[tokio::test]
    async fn task_output_modes() {
        let mut harness = Harness::new(json!({}));
        let result = harness
            .task(json!({"task": "hold here", "name": "Holder", "background": true}))
            .await
            .expect("started");
        let id = ids(&result).pop().expect("id");
        assert_eq!(harness.next_start().await, id);

        let tail = harness
            .output(json!({"task_id": "Holder", "mode": "tail", "tail_lines": 5}))
            .await
            .expect("tail");
        let shown = text(&tail);
        let lines: Vec<&str> = shown.lines().collect();
        assert_eq!(lines.len(), 6, "{shown}");
        assert!(lines[0].contains(&id), "{shown}");
        assert_eq!(
            &lines[1..],
            ["line 26", "line 27", "line 28", "line 29", "line 30"]
        );
        let details = tail.details.expect("details");
        assert_eq!(details["mode"], "tail");
        assert_eq!(details["lines"], 5);
        assert_eq!(details["status"], "running");

        let floats = harness
            .output(json!({"id": id, "mode": "tail", "tail_lines": 2.0}))
            .await
            .expect("integral float");
        assert_eq!(text(&floats).lines().count(), 3);

        let error = message(
            harness
                .output(json!({"id": id, "mode": "bogus"}))
                .await
                .expect_err("bad mode"),
        );
        assert!(error.contains("status, tail, full"), "{error}");
        let conflict = message(
            harness
                .output(json!({"id": id, "task_id": "Other"}))
                .await
                .expect_err("conflict"),
        );
        assert!(conflict.contains("`task_id`"), "{conflict}");

        let status = harness
            .output(json!({"id": id, "mode": "status"}))
            .await
            .expect("status");
        assert!(!text(&status).contains("<task-result"), "{}", text(&status));

        harness.fake.release.add_permits(1);
        harness.settle(&id).await;
        let full = harness
            .output(json!({"id": id, "mode": "full"}))
            .await
            .expect("full");
        assert_eq!(full.details.expect("details")["lines"], 30);
        let settled = harness
            .output(json!({"id": id, "mode": "status"}))
            .await
            .expect("status");
        assert!(
            text(&settled).contains("echo:hold here"),
            "{}",
            text(&settled)
        );
    }

    #[test]
    fn full_output_keeps_head_and_tail() {
        let lines: Vec<String> = (0..100).map(|n| format!("{n:09}")).collect();
        let capped = cap_lines(lines.clone(), 200);
        assert_eq!(capped.first(), lines.first());
        assert_eq!(capped.last(), lines.last());
        assert!(capped.iter().any(|line| line.contains("lines omitted")));
        assert!(capped.len() < lines.len());
        assert_eq!(cap_lines(lines.clone(), 10_000), lines);
    }

    /// §4.5 test 5: `plan-reviewer` needs one existing plan path.
    #[tokio::test]
    async fn plan_reviewer_admission() {
        let dir = tempfile::tempdir().expect("tmp");
        std::fs::create_dir_all(dir.path().join(".omo/plans")).expect("dir");
        std::fs::write(dir.path().join(".omo/plans/release-notes.md"), "# plan").expect("w");
        std::fs::write(dir.path().join(".omo/plans/other.md"), "# plan").expect("w");
        let harness = Harness::in_dir(dir, json!({}));
        let item = |task: &str| json!({"agent": "plan-reviewer", "task": task});
        let request = harness
            .scope
            .request(&item("Review .omo/plans/release-notes.md"), None)
            .expect("one plan");
        assert_eq!(request.agent.name, "plan-reviewer");
        assert!(
            harness
                .scope
                .request(&item("Review the plan"), None)
                .is_err()
        );
        assert!(
            harness
                .scope
                .request(
                    &item("Review .omo/plans/release-notes.md and .omo/plans/other.md"),
                    None
                )
                .is_err()
        );
        assert!(harness.scope.manager().list().is_empty());
    }

    /// §4.5 test 6: a settled `plan-reviewer` task is not resumed; `explore` is.
    #[tokio::test]
    async fn plan_reviewer_tasks_are_not_resumed() {
        let dir = tempfile::tempdir().expect("tmp");
        std::fs::create_dir_all(dir.path().join(".omo/plans")).expect("dir");
        std::fs::write(dir.path().join(".omo/plans/release-notes.md"), "# plan").expect("w");
        let harness = Harness::in_dir(dir, json!({}));
        let reviewer = harness
            .task(json!({"agent": "plan-reviewer", "task": "Review .omo/plans/release-notes.md"}))
            .await
            .expect("review");
        let reviewer = ids(&reviewer).pop().expect("id");
        let explore = harness
            .task(json!({"subagent_type": "explore", "task": "find the task tool"}))
            .await
            .expect("explore");
        let explore = ids(&explore).pop().expect("id");
        let manager = harness.scope.manager();
        let error = manager
            .resume(&reviewer, None, true)
            .expect_err("not resumable");
        assert!(error.contains("fresh task"), "{error}");
        let resumed = manager
            .resume(&explore, Some("more"), true)
            .expect("resumed");
        assert_eq!(resumed.runs, 2);
        harness.settle(&explore).await;
    }

    /// §4.5 tests 3 and 7: config overrides, disabled agents, and the child's `--tools`.
    #[tokio::test]
    async fn agent_config_and_tool_allowlist() {
        let harness = Harness::new(json!({"agents": {
            "explore": {"models": ["x/y"]},
            "librarian": {"disable": true}
        }}));
        let result = harness
            .task(json!({"agent": "explore", "task": "where is it"}))
            .await
            .expect("explore");
        let id = ids(&result).pop().expect("id");
        let record = harness.scope.manager().get(&id).expect("record");
        assert_eq!(record.model.as_deref(), Some("x/y"));
        assert_eq!(record.model_source, "agent");
        let explore = crate::agents::bundled_agents()
            .into_iter()
            .find(|agent| agent.name == "explore")
            .expect("explore");
        let spec = harness.spec_of(&id);
        assert_eq!(spec.tools, explore.tools);
        let args: Vec<String> = crate::runner::ProcessRunner::args(&spec)
            .into_iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let at = args
            .iter()
            .position(|arg| arg == "--tools")
            .expect("--tools");
        assert_eq!(args[at + 1], explore.tools.expect("allowlist").join(","));

        let error = message(
            harness
                .task(json!({"subagent_type": "librarian", "task": "docs"}))
                .await
                .expect_err("disabled"),
        );
        assert!(error.starts_with("Unknown agent \"librarian\""), "{error}");
        assert!(
            error.contains("explore") && !error.contains("librarian,"),
            "{error}"
        );
    }

    /// F4: a child runs under the permission preset and rules of the session that started it,
    /// read when each run starts, so neither the first run nor a resume escapes a stricter mode.
    #[tokio::test]
    async fn children_inherit_the_session_permission_mode() {
        let runtime = ExtensionRuntime::default();
        runtime.set_flag(
            PERMISSION_PRESET_FLAG,
            FlagValue::String("read-only".into()),
        );
        runtime.set_flag(
            PERMISSION_RULES_FLAG,
            FlagValue::String("bash=deny,edit=ask".into()),
        );
        let harness = Harness::with_runtime(
            json!({"agents": {"explore": {"models": ["x/y"]}}}),
            runtime.clone(),
        );
        let argv = |id: &str| -> Vec<String> {
            crate::runner::ProcessRunner::args(&harness.spec_of(id))
                .into_iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect()
        };
        let value_of = |args: &[String], flag: &str| {
            let at = args.iter().position(|arg| arg == flag)?;
            Some(args[at + 1].clone())
        };
        let result = harness
            .task(json!({"agent": "explore", "task": "where is it"}))
            .await
            .expect("explore");
        let id = ids(&result).pop().expect("id");
        harness.settle(&id).await;
        let args = argv(&id);
        assert_eq!(
            value_of(&args, "--permission-preset").as_deref(),
            Some("read-only")
        );
        assert_eq!(
            value_of(&args, "--permission").as_deref(),
            Some("bash=deny,edit=ask")
        );

        // A handle taken before the change: `scope.manager()` would register a fresh source and
        // hide whether the registered one reads live.
        let manager = harness.scope.manager();
        runtime.set_flag(PERMISSION_PRESET_FLAG, FlagValue::String("ask".into()));
        manager.resume(&id, Some("more"), true).expect("resumed");
        tokio::time::timeout(LIMIT, manager.wait(&id, Some(LIMIT)))
            .await
            .expect("settled in time");
        assert_eq!(
            value_of(&argv(&id), "--permission-preset").as_deref(),
            Some("ask")
        );
    }

    /// A queued run takes the mode in force when it starts, not when it was queued. No call to
    /// `Shared::manager` happens after the change, so only the source's own live read can see it.
    #[tokio::test]
    async fn a_queued_run_reads_the_mode_when_it_starts() {
        let runtime = ExtensionRuntime::default();
        runtime.set_flag(
            PERMISSION_PRESET_FLAG,
            FlagValue::String("read-only".into()),
        );
        let mut harness = Harness::with_runtime(
            json!({"agents": {"explore": {"models": ["x/y"]}}, "task": {"default_concurrency": 1}}),
            runtime.clone(),
        );
        let first = harness
            .task(json!({"agent": "explore", "task": "hold the only slot", "background": true}))
            .await
            .expect("first");
        let first_id = ids(&first).pop().expect("id");
        assert_eq!(harness.next_start().await, first_id);
        let second = harness
            .task(json!({"agent": "explore", "task": "wait for a slot", "background": true}))
            .await
            .expect("second");
        let second_id = ids(&second).pop().expect("id");
        let manager = harness.scope.manager();
        // Let the queued run's own task reach its slot wait before the mode changes, so a read
        // taken anywhere before the slot is granted sees the old mode.
        for _ in 0..3 {
            tokio::task::yield_now().await;
        }
        runtime.set_flag(PERMISSION_PRESET_FLAG, FlagValue::String("ask".into()));
        harness.fake.release.add_permits(1);
        tokio::time::timeout(LIMIT, manager.wait(&first_id, Some(LIMIT)))
            .await
            .expect("first settled");
        tokio::time::timeout(LIMIT, manager.wait(&second_id, Some(LIMIT)))
            .await
            .expect("second settled");
        assert_eq!(
            harness.spec_of(&first_id).permissions.preset.as_deref(),
            Some("read-only")
        );
        assert_eq!(
            harness.spec_of(&second_id).permissions.preset.as_deref(),
            Some("ask")
        );
    }

    /// A manager handle taken while the runtime was live keeps the last mode once it is retired.
    #[tokio::test]
    async fn a_retired_runtime_keeps_the_last_mode() {
        let runtime = ExtensionRuntime::default();
        runtime.set_flag(
            PERMISSION_PRESET_FLAG,
            FlagValue::String("read-only".into()),
        );
        let harness = Harness::with_runtime(
            json!({"agents": {"explore": {"models": ["x/y"]}}}),
            runtime.clone(),
        );
        let result = harness
            .task(json!({"agent": "explore", "task": "first"}))
            .await
            .expect("explore");
        let id = ids(&result).pop().expect("id");
        harness.settle(&id).await;
        let manager = harness.scope.manager();
        runtime.invalidate("session replaced");
        manager.resume(&id, Some("more"), true).expect("resumed");
        tokio::time::timeout(LIMIT, manager.wait(&id, Some(LIMIT)))
            .await
            .expect("settled in time");
        assert_eq!(
            harness.spec_of(&id).permissions.preset.as_deref(),
            Some("read-only")
        );
    }

    /// NF-1: an extension instance whose runtime a reload retired asks for the manager (as the
    /// process-wide workflow scheduler does); it must not replace the live source with an empty one.
    #[tokio::test]
    async fn a_stale_registration_after_retirement_keeps_the_mode() {
        let runtime = ExtensionRuntime::default();
        runtime.set_flag(
            PERMISSION_PRESET_FLAG,
            FlagValue::String("read-only".into()),
        );
        let harness = Harness::with_runtime(
            json!({"agents": {"explore": {"models": ["x/y"]}}}),
            runtime.clone(),
        );
        let result = harness
            .task(json!({"agent": "explore", "task": "first"}))
            .await
            .expect("explore");
        let id = ids(&result).pop().expect("id");
        harness.settle(&id).await;
        runtime.invalidate("session replaced");
        let manager = harness.scope.manager();
        manager.resume(&id, Some("more"), true).expect("resumed");
        tokio::time::timeout(LIMIT, manager.wait(&id, Some(LIMIT)))
            .await
            .expect("settled in time");
        assert_eq!(
            harness.spec_of(&id).permissions.preset.as_deref(),
            Some("read-only")
        );
    }

    /// NF-1: a reload builds a second, live instance on the same state root and retires the old
    /// runtime; the retired instance asking for the manager must not replace the live instance's
    /// source. The live mode differs from the old one, so a clobber by the old keep-last or by an
    /// empty source is visible.
    #[tokio::test]
    async fn a_retired_instance_cannot_clobber_a_different_live_instance() {
        let view = json!({"agents": {"explore": {"models": ["x/y"]}}});
        let old = ExtensionRuntime::default();
        old.set_flag(
            PERMISSION_PRESET_FLAG,
            FlagValue::String("read-only".into()),
        );
        let harness = Harness::with_runtime(view.clone(), old.clone());
        let result = harness
            .task(json!({"agent": "explore", "task": "first"}))
            .await
            .expect("explore");
        let id = ids(&result).pop().expect("id");
        harness.settle(&id).await;
        let live = ExtensionRuntime::default();
        live.set_flag(
            PERMISSION_PRESET_FLAG,
            FlagValue::String("accept-edits".into()),
        );
        let mut scope = TaskScope::detached(
            harness.scope.shared.config.clone(),
            harness._dir.path().to_path_buf(),
            "S",
            view,
        );
        Arc::get_mut(&mut scope.shared).expect("unshared").runtime = Some(live);
        let manager = scope.manager();
        old.invalidate("reload");
        let _stale = harness.scope.manager();
        manager.resume(&id, Some("more"), true).expect("resumed");
        tokio::time::timeout(LIMIT, manager.wait(&id, Some(LIMIT)))
            .await
            .expect("settled in time");
        assert_eq!(
            harness.spec_of(&id).permissions.preset.as_deref(),
            Some("accept-edits")
        );
    }

    /// Once the runtime is retired, a run that starts later still gets the parent's exclusions and
    /// mode (the last values read while it was active), not an empty exclusion list.
    #[tokio::test]
    async fn a_retired_runtime_keeps_the_last_exclusions_and_mode() {
        let excluded = vec!["computer".to_owned(), "computer_*".to_owned()];
        let runtime = ExtensionRuntime::default();
        runtime.bind(Arc::new(Excluding(excluded.clone())));
        runtime.set_flag(
            PERMISSION_PRESET_FLAG,
            FlagValue::String("read-only".into()),
        );
        let harness = Harness::with_runtime(
            json!({"agents": {"explore": {"models": ["x/y"]}}}),
            runtime.clone(),
        );
        let result = harness
            .task(json!({"agent": "explore", "task": "first"}))
            .await
            .expect("explore");
        let id = ids(&result).pop().expect("id");
        harness.settle(&id).await;
        let manager = harness.scope.manager();
        runtime.invalidate("session replaced");
        manager.resume(&id, Some("more"), true).expect("resumed");
        tokio::time::timeout(LIMIT, manager.wait(&id, Some(LIMIT)))
            .await
            .expect("settled in time");
        let spec = harness.spec_of(&id);
        assert_eq!(spec.permissions.preset.as_deref(), Some("read-only"));
        assert_eq!(spec.permissions.exclude_tools, excluded);
    }

    /// Exclusions of a session bound after the source was registered are read live when a later
    /// run starts.
    #[tokio::test]
    async fn exclusions_bound_after_registration_are_read_live() {
        let runtime = ExtensionRuntime::default();
        let harness = Harness::with_runtime(
            json!({"agents": {"explore": {"models": ["x/y"]}}}),
            runtime.clone(),
        );
        let result = harness
            .task(json!({"agent": "explore", "task": "first"}))
            .await
            .expect("explore");
        let id = ids(&result).pop().expect("id");
        harness.settle(&id).await;
        assert!(harness.spec_of(&id).permissions.exclude_tools.is_empty());
        let manager = harness.scope.manager();
        runtime.bind(Arc::new(Excluding(vec!["computer".into()])));
        manager.resume(&id, Some("more"), true).expect("resumed");
        tokio::time::timeout(LIMIT, manager.wait(&id, Some(LIMIT)))
            .await
            .expect("settled in time");
        assert_eq!(
            harness.spec_of(&id).permissions.exclude_tools,
            vec!["computer".to_owned()]
        );
    }

    /// The session's `--exclude-tools` entries as the bound session reports them.
    struct Excluding(Vec<String>);

    impl maho_ext_api::ExtensionActions for Excluding {
        fn send_message(
            &self,
            _: maho_ext_api::CustomMessage,
            _: maho_ext_api::SendMessageOptions,
        ) -> Result<(), maho_ext_api::ExtensionFailure> {
            Ok(())
        }
        fn send_user_message(
            &self,
            _: maho_ext_api::UserMessageContent,
            _: maho_ext_api::SendUserMessageOptions,
        ) -> Result<(), maho_ext_api::ExtensionFailure> {
            Ok(())
        }
        fn append_entry(
            &self,
            _: &str,
            _: Option<Value>,
        ) -> Result<(), maho_ext_api::ExtensionFailure> {
            Ok(())
        }
        fn get_all_tools(
            &self,
        ) -> Result<Vec<maho_ext_api::ToolInfo>, maho_ext_api::ExtensionFailure> {
            Ok(Vec::new())
        }
        fn excluded_tool_names(&self) -> Result<Vec<String>, maho_ext_api::ExtensionFailure> {
            Ok(self.0.clone())
        }
    }

    /// A child inherits the parent's `--exclude-tools` (GOAT's `computer` ban), added to the
    /// exclusions of its own agent definition.
    #[tokio::test]
    async fn children_inherit_the_session_tool_exclusions() {
        let runtime = ExtensionRuntime::default();
        runtime.bind(Arc::new(Excluding(vec![
            "computer".into(),
            "computer_*".into(),
            "bash".into(),
        ])));
        let harness = Harness::with_runtime(
            json!({"agents": {"explore": {"models": ["x/y"], "disallowed_tools": ["bash", "eval"]}}}),
            runtime,
        );
        let result = harness
            .task(json!({"agent": "explore", "task": "where is it"}))
            .await
            .expect("explore");
        let id = ids(&result).pop().expect("id");
        harness.settle(&id).await;
        let args: Vec<String> = crate::runner::ProcessRunner::args(&harness.spec_of(&id))
            .into_iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let at = args
            .iter()
            .position(|arg| arg == "--exclude-tools")
            .expect("--exclude-tools");
        let excluded: Vec<&str> = args[at + 1].split(',').collect();
        for tool in ["bash", "eval", "computer", "computer_*"] {
            assert_eq!(
                excluded.iter().filter(|name| **name == tool).count(),
                1,
                "{tool} in {excluded:?}"
            );
        }
    }

    /// The real process runner: argv at the exec boundary carries the mode, nothing of
    /// `--mcp-config` and not the prompt, which arrives on stdin.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_real_child_argv_has_the_mode_and_no_mcp_config() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tmp");
        let dump = dir.path().join("argv.txt");
        let input = dir.path().join("stdin.txt");
        let script = dir.path().join("fake-mhc.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done > '{}'\ncat > '{}'\nprintf done\n",
                dump.display(),
                input.display()
            ),
        )
        .expect("script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let runtime = ExtensionRuntime::default();
        runtime.set_flag(
            PERMISSION_PRESET_FLAG,
            FlagValue::String("read-only".into()),
        );
        runtime.set_flag(
            PERMISSION_RULES_FLAG,
            FlagValue::String("bash=deny,edit=ask".into()),
        );
        runtime.set_flag(
            "mcp-config",
            FlagValue::String("/run/sentinel-token-file.json".into()),
        );
        let config = TaskExtension {
            agent_dir: Some(dir.path().join("agent")),
            runner: Arc::new(crate::runner::ProcessRunner::new(&script)),
            available_models: Arc::new(|| AVAILABLE.iter().map(|m| (*m).to_owned()).collect()),
            isolation: None,
            observers: Vec::new(),
            hooks: HookChain::default(),
            addons: Vec::new(),
        };
        let mut scope = TaskScope::detached(
            config,
            dir.path().to_path_buf(),
            "S",
            json!({"agents": {"explore": {"models": ["x/y"]}}}),
        );
        Arc::get_mut(&mut scope.shared).expect("unshared").runtime = Some(runtime);
        let result = run_task_tool(
            Arc::clone(&scope.shared),
            json!({"agent": "explore", "task": "where is it"}),
            (*scope.info).clone(),
            CancelToken::default(),
        )
        .await
        .expect("explore");
        let id = ids(&result).pop().expect("id");
        let record = tokio::time::timeout(LIMIT, scope.manager().wait(&id, Some(LIMIT)))
            .await
            .expect("in time")
            .expect("record");
        assert!(!record.status.is_active());
        let argv = std::fs::read_to_string(&dump).expect("argv dump");
        let lines: Vec<&str> = argv.lines().collect();
        let at = lines
            .iter()
            .position(|l| *l == "--permission-preset")
            .expect("preset flag");
        assert_eq!(
            &lines[at..at + 4],
            [
                "--permission-preset",
                "read-only",
                "--permission",
                "bash=deny,edit=ask"
            ]
        );
        let input = std::fs::read_to_string(&input).expect("stdin dump");
        assert_eq!(input, "where is it");
        assert!(!argv.contains("where is it"), "{argv}");
        assert!(
            !argv.contains("mcp-config") && !argv.contains("sentinel-token-file"),
            "{argv}"
        );
    }

    /// §5.7 test 3 (prompt part) and the librarian's date: the child's system prompt file.
    #[tokio::test]
    async fn category_append_and_date_reach_the_prompt_file() {
        let harness = Harness::new(json!({"categories": {
            "quick": {"models": ["u/m"], "prompt_append": "P"}
        }}));
        let result = harness
            .task(json!({"category": "quick", "task": "bump it"}))
            .await
            .expect("quick");
        let id = ids(&result).pop().expect("id");
        let record = harness.scope.manager().get(&id).expect("record");
        assert_eq!(record.model.as_deref(), Some("u/m"));
        assert_eq!(record.model_source, "category:quick");
        let state = harness.scope.manager().state().clone();
        let prompt = std::fs::read_to_string(state.prompt_path(&id)).expect("prompt");
        assert!(prompt.ends_with('P'), "{prompt}");

        let result = harness
            .task(json!({"agent": "librarian", "task": "look it up"}))
            .await
            .expect("librarian");
        let id = ids(&result).pop().expect("id");
        let prompt = std::fs::read_to_string(state.prompt_path(&id)).expect("prompt");
        assert!(
            !prompt.contains(crate::agents::DATE_PLACEHOLDER),
            "{prompt}"
        );
        let date = prompt
            .split_once("Today's date is ")
            .map(|(_, rest)| &rest[..10])
            .expect("date sentence");
        assert!(
            date.chars().enumerate().all(|(i, c)| if i == 4 || i == 7 {
                c == '-'
            } else {
                c.is_ascii_digit()
            }),
            "{date}"
        );
        assert_eq!(record_model(&harness, &id).as_deref(), Some(AVAILABLE[0]));
    }

    /// §5.7 test 7 (shared entry point): built-in categories through `TaskScope::request`, which
    /// workflow nodes, workpool agents and team members use.
    #[tokio::test]
    async fn scope_requests_use_builtin_categories() {
        let harness = Harness::new(json!({}));
        for category in ["quick", "deep", "unspecified-high"] {
            let request = harness
                .scope
                .request(&json!({"category": category, "prompt": "go"}), None)
                .expect("request");
            assert!(request.background);
            assert_eq!(request.task, "go");
            assert!(request.choice.prompt_append.is_some(), "{category}");
            assert!(
                request
                    .choice
                    .source
                    .starts_with(&format!("category:{category}")),
                "{category}: {}",
                request.choice.source
            );
            assert!(request.choice.model.is_some(), "{category}");
        }
        let error = harness
            .scope
            .request(&json!({"category": "nope", "task": "go"}), None)
            .expect_err("unknown");
        assert!(error.contains("quick"), "{error}");
    }
}

#[cfg(test)]
mod option_tests {
    use super::*;
    use maho_ext_api::{EventBus, ExtensionSessionProfile, LoadedExtension, SourceInfo};

    fn api() -> ExtensionApi {
        ExtensionApi::new(
            LoadedExtension::new("task", "/tmp".into(), SourceInfo::default()),
            ExtensionSessionProfile::default(),
            EventBus::default(),
            ExtensionRuntime::default(),
        )
    }

    /// task-integration.md §15.2 test 3 (wake part): with `--no-omo-task` a state request is
    /// still answered, with nothing active; with the tools on, this responder stays silent.
    #[test]
    fn switched_off_tools_answer_wake_requests_idle() {
        let mut api = api();
        register_idle_wake_answer(&mut api);
        let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
        let sink = Arc::clone(&seen);
        let _listener = api.events.on(
            "wake_source_state",
            Arc::new(move |payload| lock(&sink).push(payload.clone())),
        );
        api.events.emit("wake_source_state_request", &json!({}));
        assert!(lock(&seen).is_empty());
        api.runtime.set_flag(TASK_FLAG, FlagValue::Boolean(false));
        assert!(switched_off(&api.runtime));
        api.events.emit("wake_source_state_request", &json!({}));
        let seen = lock(&seen).clone();
        let sources: Vec<&str> = seen
            .iter()
            .filter_map(|payload| payload["source"].as_str())
            .collect();
        assert_eq!(sources, WAKE_SOURCES);
        assert!(
            seen.iter().all(|payload| payload["activeCount"] == json!(0)
                && payload["kind"] == json!("children"))
        );
    }

    /// task-integration.md §9 test 5 and the empty-list rule: the allowlist is the requested
    /// tools within what the agent allows.
    #[test]
    fn tool_allowlist_respects_the_agent() {
        let mut agent = crate::agents::bundled_agents().remove(0);
        agent.tools = None;
        assert_eq!(
            tool_allowlist(
                &agent,
                Some(vec!["read".into(), "grep".into(), "read".into()])
            ),
            Ok(Some(vec!["read".to_owned(), "grep".to_owned()]))
        );
        assert!(tool_allowlist(&agent, Some(Vec::new())).is_err());
        assert_eq!(tool_allowlist(&agent, None), Ok(None));
        agent.tools = Some(vec!["read".into()]);
        assert_eq!(
            tool_allowlist(&agent, Some(vec!["read".into(), "bash".into()])),
            Ok(Some(vec!["read".to_owned()]))
        );
        assert!(tool_allowlist(&agent, Some(vec!["bash".into()])).is_err());
    }

    #[test]
    fn list_parameters_must_be_string_arrays() {
        assert_eq!(string_list_param(&json!({}), "tools"), Ok(None));
        assert_eq!(
            string_list_param(&json!({"tools": ["a", " b "]}), "tools"),
            Ok(Some(vec!["a".to_owned(), "b".to_owned()]))
        );
        assert!(string_list_param(&json!({"tools": "a"}), "tools").is_err());
        assert!(string_list_param(&json!({"tools": [1]}), "tools").is_err());
    }
}
