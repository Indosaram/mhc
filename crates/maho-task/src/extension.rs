//! The delegation tools on the maho extension API: `task` (spawn one or a batch, foreground or
//! background), `task_output` (retrieve or wait for a result), `task_list`, `task_resume`,
//! `task_cancel`, and the `/tasks` command. Background results are delivered back to the session
//! as a follow-up message when they settle.
use crate::agents::{DEFAULT_AGENT, Discovery, discover};
use crate::control::{self, Caller, ContextUi, GatewaySteer, SteerChannel};
use crate::isolation::{IsolationOverrides, TaskObserver, WorkspaceIsolation};
use crate::manager::{SpawnRequest, TaskManager, TaskManagerOptions, TaskOptions};
use crate::models::{
    CatalogModel, CategoryUnavailable, ModelContext, ModelRequest, category_description,
    category_names, choose_model, inherit_fast_tier,
};
use crate::record::{StateDir, default_state_root, now_ms, sweep_expired};
use crate::runner::{CancelToken, TaskRunner};
use crate::settings::{Lineage, TASK_ID_ENV, TaskSettings, can_spawn_at_depth};
use crate::skills::{DirSkillResolver, skill_block, skill_roots};
use crate::summary::status_line;
use crate::usage::{USAGE_HINT_FLAG, usage_message};
use crate::warnings::{CATEGORY_UNAVAILABLE_TYPE, first_warning, warning_details, warning_text};
use maho_ext_api::{
    BeforeAgentStartEventResult, CustomMessage, DeliverAs, EventKind, EventResult, Extension,
    ExtensionApi, ExtensionContext, ExtensionEvent, ExtensionRuntime, ExtensionUi, FlagType,
    FlagValue, NotificationType, SendMessageOptions, ServiceTier, ToolCall, ToolContent,
    ToolDefinition, ToolError, ToolResult,
};
use maho_lsp::hooks::HookChain;
use serde_json::{Value, json};
use std::collections::HashMap;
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
    /// `provider/id` of the models with usable credentials (called once, lazily).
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
    /// configuration `view`. Background results are not delivered anywhere.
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
        let discovery = discover(&cwd, config.agent_dir.as_deref(), view.get("agents"));
        let steer = steer_channel(config.agent_dir.as_deref(), &view);
        let shared = Arc::new(Shared {
            config,
            cwd: cwd.clone(),
            view,
            settings,
            discovery,
            lineage,
            available: OnceLock::new(),
            sender: None,
            steer,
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
            maho_ext_api::diagnostic(&format!("task: {note}"));
        }
        request.background = true;
        Ok(request)
    }
    /// The session's message sender, when it has one.
    pub fn notifier(&self) -> Option<Notifier> {
        let sender = self.shared.sender.clone()?;
        Some(Arc::new(
            move |custom_type: &str, text: &str, details: Value| {
                sender
                    .send_message(
                        CustomMessage {
                            custom_type: custom_type.to_owned(),
                            content: vec![ToolContent::text(text)],
                            display: true,
                            details: Some(details),
                        },
                        SendMessageOptions {
                            trigger_turn: true,
                            deliver_as: Some(DeliverAs::FollowUp),
                        },
                    )
                    .map_err(|error| error.to_string())
            },
        ))
    }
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
}

static MANAGERS: Mutex<Option<HashMap<PathBuf, Arc<TaskManager>>>> = Mutex::new(None);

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
    discovery: Discovery,
    /// Depth and root session of this process.
    lineage: Lineage,
    available: OnceLock<Vec<String>>,
    sender: Option<Arc<ExtensionApi>>,
    /// Steering channel into running children (task-control.md §1.1).
    steer: Option<Arc<dyn SteerChannel>>,
    /// The session's runtime, for the `omo-task` switch (`None` outside a live session).
    runtime: Option<ExtensionRuntime>,
}

impl Shared {
    fn available(&self) -> &[String] {
        self.available
            .get_or_init(|| (self.config.available_models)())
    }

    /// Whether `--no-omo-task` switched the tools off for this session.
    fn switched_off(&self) -> bool {
        self.runtime.as_ref().is_some_and(switched_off)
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
        let base = self
            .config
            .agent_dir
            .clone()
            .unwrap_or_else(|| self.cwd.join(".omo"));
        default_state_root(&base, session_id)
    }

    fn manager(&self, session_id: &str) -> Arc<TaskManager> {
        let root = self.state_root(session_id);
        let manager = {
            let mut managers = lock(&MANAGERS);
            let managers = managers.get_or_insert_with(HashMap::new);
            Arc::clone(managers.entry(root.clone()).or_insert_with(|| {
                let mut observers = self.config.observers.clone();
                observers.push(Arc::new(crate::rpc::UpdateObserver {
                    session: session_id.to_owned(),
                }));
                TaskManager::new(TaskManagerOptions {
                    state: StateDir::new(root),
                    settings: self.settings.clone(),
                    runner: Arc::clone(&self.config.runner),
                    isolation: self.config.isolation.clone(),
                    observers,
                    hooks: self.config.hooks.clone(),
                    depth: self.lineage.depth,
                })
            }))
        };
        manager.set_steer_channel(self.steer.clone());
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
        }
        manager
    }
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

#[derive(Clone)]
struct CallInfo {
    cwd: PathBuf,
    session_id: String,
    parent_model: Option<String>,
    /// The credentialed catalog when the calling session runs on the priority service tier
    /// (task-integration.md §10); `None` otherwise.
    fast_catalog: Option<Arc<Vec<CatalogModel>>>,
    /// The calling session's UI, for warnings.
    ui: Option<Arc<dyn ExtensionUi>>,
}

impl CallInfo {
    fn plain(cwd: PathBuf, session_id: &str) -> Self {
        Self {
            cwd,
            session_id: session_id.to_owned(),
            parent_model: None,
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

fn call_info(call: &ToolCall<'_>, fallback_cwd: &Path) -> CallInfo {
    match call.context {
        Some(context) => {
            let host = context
                .as_any()
                .and_then(|any| any.downcast_ref::<ExtensionContext>());
            CallInfo {
                cwd: context.cwd().to_path_buf(),
                session_id: context.session_manager().session_id().to_owned(),
                parent_model: context
                    .model()
                    .map(|model| format!("{}/{}", model.provider, model.id)),
                fast_catalog: host.and_then(fast_catalog),
                ui: host.map(|ctx| Arc::clone(&ctx.ui)),
            }
        }
        None => CallInfo::plain(fallback_cwd.to_path_buf(), "default"),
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
    let task = str_param(item, "task").ok_or("Missing required parameter: task")?;
    let agent_name = str_param(item, "agent").unwrap_or(DEFAULT_AGENT);
    let Some(agent) = shared.discovery.get(agent_name) else {
        return Err(format!(
            "Unknown agent \"{agent_name}\". Available agents: {}",
            shared.discovery.names().join(", ")
        ));
    };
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
    let mut choice = choose_model(
        agent,
        &ModelRequest {
            explicit_model: str_param(item, "model"),
            category: str_param(item, "category"),
        },
        &ModelContext {
            view: Some(&shared.view),
            available: shared.available(),
            parent_model: info.parent_model.as_deref(),
        },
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
        options: TaskOptions {
            description: str_param(item, "description").map(str::to_owned),
            task_summary: str_param(item, "task_summary").map(str::to_owned),
            tools,
            skill_prefix,
            isolation,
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
    let context = str_param(&params, "context");
    let background = bool_param(&params, "background");
    let items: Vec<Value> = match params.get("tasks").and_then(Value::as_array) {
        Some(items) if !items.is_empty() => items.clone(),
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
    for request in requests {
        started.push(manager.start(request).map_err(ToolError::Message)?);
    }
    crate::rpc::publish_updates(manager.state(), &info.session_id);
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
    for record in started.iter().filter(|record| !record.background) {
        tokio::select! {
            _ = manager.wait(&record.id, None) => {}
            () = cancel.cancelled() => {
                for record in started.iter().filter(|record| !record.background) {
                    manager.cancel(&record.id);
                }
                return Err(ToolError::Aborted);
            }
        }
        if let Some(text) = manager.result_text(&record.id) {
            sections.push(text);
        }
    }
    let ids: Vec<&str> = started.iter().map(|record| record.id.as_str()).collect();
    Ok(text_result(sections.join("\n\n"), json!({"ids": ids})))
}

async fn run_output_tool(
    shared: Arc<Shared>,
    params: Value,
    info: CallInfo,
) -> Result<ToolResult, ToolError> {
    let manager = shared.manager(&info.session_id);
    let id = str_param(&params, "id")
        .ok_or_else(|| ToolError::Message("Missing required parameter: id".into()))?;
    let record = if bool_param(&params, "wait").unwrap_or(false) {
        let requested = params
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .map(Duration::from_millis);
        manager
            .wait(id, Some(shared.settings.wait_for(requested)))
            .await
    } else {
        manager.get(id)
    };
    let Some(record) = record else {
        return Err(ToolError::Message(format!("Unknown task \"{id}\"")));
    };
    let text = if record.status.is_active() {
        format!(
            "{}\nThe task is still {}.",
            status_line(&record),
            record.status.as_str()
        )
    } else {
        manager.result_text(id).unwrap_or_default()
    };
    Ok(text_result(
        text,
        json!({"id": record.id, "status": record.status.as_str()}),
    ))
}

fn list_text(manager: &TaskManager) -> String {
    let records = manager.list();
    if records.is_empty() {
        return "No tasks in this session.".to_owned();
    }
    records
        .iter()
        .map(status_line)
        .collect::<Vec<_>>()
        .join("\n")
}

fn tool_description(shared: &Shared) -> String {
    let mut text = String::from(
        "Delegate work to a subagent that runs as its own mhc session with a fresh context.\n\
Give `task` a self-contained assignment (target files, the change, how to tell it is done); the subagent cannot see this conversation. \
Use `tasks` with a shared `context` to run several independent subagents concurrently. \
Foreground calls return each `<task-result>`; `background: true` returns an id at once and the result is delivered as a follow-up message when the subagent finishes (do not poll; use task_output only when blocked on it). \
A finished task keeps its session: task_resume sends it a follow-up instead of starting over.\n\nAgents:\n",
    );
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
            "\nCategories (`category` picks the model configured for that kind of work):\n",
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
        "category": {"type": "string", "description": "Configured category whose model to use"},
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
            let info = call_info(&call, &shared.cwd);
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
                    result = &mut future => result,
                    () = signal.cancelled() => {
                        cancel.cancel();
                        // Dropping the future here would skip the handler's own cancellation branch,
                        // leaving the children it started running; give it a bounded grace to stop.
                        let _ = tokio::time::timeout(CANCEL_GRACE, &mut future).await;
                        Err(ToolError::Aborted)
                    }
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
        let settings = TaskSettings::from_view(Some(&loaded.view));
        let lineage = Lineage::current();
        if !can_spawn_at_depth(settings.max_depth, lineage.depth) {
            return None;
        }
        let discovery = discover(
            &api.cwd,
            self.agent_dir.as_deref(),
            loaded.view.get("agents"),
        );
        let steer = steer_channel(self.agent_dir.as_deref(), &loaded.view);
        Some(Arc::new(Shared {
            config: self.clone(),
            cwd: api.cwd.clone(),
            view: loaded.view,
            settings,
            discovery,
            lineage,
            available: OnceLock::new(),
            steer,
            runtime: Some(api.runtime.clone()),
            sender: Some(Arc::new(ExtensionApi::new(
                api.registered.clone(),
                api.profile.clone(),
                api.events.clone(),
                api.runtime.clone(),
            ))),
        }))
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
        properties.insert("tasks".into(), json!({"type": "array", "description": "Batch of independent tasks run concurrently", "items": {"type": "object", "properties": task_item_properties(), "required": ["task"]}}));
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
            "Get a delegated task's result (`<task-result>`) or its current status. `wait: true` blocks until it settles or `timeout_ms` passes.".to_owned(),
            id_schema(json!({"wait": {"type": "boolean"}, "timeout_ms": {"type": "number"}})),
            Arc::new(|shared, params, info, _| Box::pin(run_output_tool(shared, params, info)))),
        define(shared, "task_list", "Task List",
            "List this session's delegated tasks with their status.".to_owned(),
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
                    return Ok(text_result(format!("Resumed task {} in the background (run {}).", record.id, record.runs), json!({"id": record.id})));
                }
                tokio::select! {
                    _ = manager.wait(&record.id, None) => {}
                    () = cancel.cancelled() => { manager.cancel(&record.id); return Err(ToolError::Aborted); }
                }
                Ok(text_result(manager.result_text(&record.id).unwrap_or_default(), json!({"id": record.id})))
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
            let answer = crate::rpc::model_routing(&crate::rpc::RoutingInputs {
                cwd: &shared.cwd,
                view: &loaded.view,
                config_errors,
                discovery: &shared.discovery,
                available: shared.available(),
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
            let preview = matches!(event, ExtensionEvent::BeforeAgentStart(start) if start.preview);
            let enabled = !turn_shared.switched_off()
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
        let Some(shared) = self.shared(api) else {
            return;
        };
        for definition in definitions(&shared) {
            if let Err(error) = api.try_register_tool(definition) {
                maho_ext_api::diagnostic(&format!("task: {error}"));
            }
        }
        let slot: AttachedSlot = Arc::default();
        register_session_hooks(api, &shared, &slot);
        register_rpc(api, &shared, &slot);
        let command_shared = Arc::clone(&shared);
        api.register_command(
            "tasks",
            Some("List delegated tasks of this session".to_owned()),
            None,
            Arc::new(move |_raw, ctx| {
                let text = if command_shared.switched_off() {
                    SWITCHED_OFF_NOTICE.to_owned()
                } else {
                    list_text(&command_shared.manager(ctx.session_manager.session_id()))
                };
                Box::pin(async move {
                    ctx.ui.notify(&text, NotificationType::Info);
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
    }
}

#[cfg(test)]
mod tests {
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
