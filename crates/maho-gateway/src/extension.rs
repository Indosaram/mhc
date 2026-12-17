//! The `<builtin:gateway>` extension: endpoint registration and inbox polling for long-lived
//! sessions, control records applied in the same poll loop, the `session_list` /
//! `session_send` tools and the `thread_*` tools.

use crate::control::{self, ControlHost, ReasoningScope};
use crate::message::{InboxWake, Receiver};
use crate::rules::{RulesInjector, rules_db_path, scopes_from_view};
use crate::settings::Settings;
use crate::store::{Endpoint, Store, TurnState, VERSION, now};
use crate::threads::{
    self, BOOT_ENV, LaunchPermissions, SessionLauncher, THREAD_TOOL_NAMES, ThreadCaller, ThreadEnv,
};
use crate::tools::{self, Caller, LIST_TOOL, SEND_TOOL, ToolOutcome};
use maho_ext_api::{
    AbortSource, AgentToolResult, BeforeAgentStartEventResult, EventKind, EventResult, Extension,
    ExtensionApi, ExtensionContext, ExtensionEvent, ExtensionFailure, ExtensionMode,
    ExtensionRuntime, FlagValue, InputSource, ModelThinkingLevel, SendUserMessageOptions,
    ToolDefinition, ToolError, ToolExposure, UserMessageContent,
};
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The gateway extension. `root: None` uses `<agent dir>/gateway` (or `$MAHO_GATEWAY_DIR`) of the
/// session; `settings: None` loads them from the session's `omo.jsonc` and environment;
/// `launcher: None` makes `thread_create` and the reopening `thread_handoff` unsupported.
#[derive(Clone, Debug, Default)]
pub struct GatewayExtension {
    pub root: Option<PathBuf>,
    pub settings: Option<Settings>,
    pub launcher: Option<Arc<dyn SessionLauncher>>,
}

/// Whether sessions of `mode` register an endpoint and receive deliveries (long-lived ones only).
pub fn receives_in(mode: ExtensionMode) -> bool {
    matches!(mode, ExtensionMode::Tui | ExtensionMode::Rpc)
}

struct Poller {
    session_id: String,
    stop: Arc<AtomicBool>,
}

struct State {
    store: Mutex<Option<Store>>,
    settings: Settings,
    hop: Arc<AtomicU32>,
    poller: Mutex<Option<Poller>>,
    sender: Arc<ExtensionApi>,
    launcher: Option<Arc<dyn SessionLauncher>>,
    turn: Arc<Mutex<Option<TurnState>>>,
    /// When the current (or last) turn started, Unix ms.
    turn_started_ms: Arc<AtomicU64>,
    /// Thinking level to restore after a `scope: turn` change, and whether that turn started.
    reasoning_restore: Arc<Mutex<Option<(ModelThinkingLevel, bool)>>>,
}

/// The receiving session's side of control records.
struct SessionControl {
    ctx: ExtensionContext,
    sender: Arc<ExtensionApi>,
    handle: Option<tokio::runtime::Handle>,
    turn: Arc<Mutex<Option<TurnState>>>,
    turn_started_ms: Arc<AtomicU64>,
    reasoning_restore: Arc<Mutex<Option<(ModelThinkingLevel, bool)>>>,
}

const MODEL_SWITCH_WAIT: Duration = Duration::from_secs(30);

impl ControlHost for SessionControl {
    fn is_idle(&self) -> bool {
        lock(&self.turn).as_ref().is_none_or(|turn| !turn.running)
    }

    fn running_turn(&self) -> Option<String> {
        lock(&self.turn)
            .as_ref()
            .filter(|turn| turn.running)
            .map(|turn| turn.id.clone())
    }

    fn interrupt(&self) -> Result<(), String> {
        self.ctx
            .abort(Some(AbortSource::User))
            .map_err(|error| error.to_string())
    }

    fn stop_turn_jobs(&self) -> Vec<maho_ext_api::BackgroundJob> {
        maho_ext_api::stop_background_jobs(
            self.ctx.session_manager.session_id(),
            self.turn_started_ms.load(Ordering::SeqCst),
        )
    }

    fn close(&self) -> Result<(), String> {
        self.ctx.shutdown().map_err(|error| error.to_string())
    }

    fn set_model(&self, model: &str, provider: Option<&str>) -> Result<String, String> {
        let registry = &self.ctx.model_registry;
        let (provider, id) = match provider {
            Some(provider) => (Some(provider), model),
            None => match model.split_once('/') {
                Some((provider, id)) if registry.find(provider, id).is_some() => {
                    (Some(provider), id)
                }
                _ => (None, model),
            },
        };
        let found = match provider {
            Some(provider) => registry.find(provider, id),
            None => {
                let mut matches: Vec<_> = registry
                    .get_all()
                    .into_iter()
                    .filter(|candidate| candidate.id == id)
                    .collect();
                if matches.len() > 1 {
                    return Err(format!(
                        "model {id} exists for several providers; pass provider"
                    ));
                }
                matches.pop()
            }
        };
        let found = found.ok_or_else(|| format!("unknown model {model}"))?;
        let label = format!("{}/{}", found.provider, found.id);
        let handle = self
            .handle
            .clone()
            .ok_or_else(|| "no async runtime to switch the model on".to_owned())?;
        let sender = Arc::clone(&self.sender);
        let (done, result) = std::sync::mpsc::channel();
        handle.spawn(async move {
            let _ = done.send(
                sender
                    .set_model(found)
                    .await
                    .map_err(|error| error.to_string()),
            );
        });
        match result.recv_timeout(MODEL_SWITCH_WAIT) {
            Ok(Ok(true)) => Ok(label),
            Ok(Ok(false)) => Err(format!(
                "model {label} could not be selected (no credentials?)"
            )),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(format!("switching to {label} did not finish")),
        }
    }

    fn set_reasoning(&self, level: &str, scope: ReasoningScope) -> Result<(), String> {
        let wanted: ModelThinkingLevel =
            serde_json::from_value(serde_json::Value::String(level.to_owned()))
                .map_err(|_| format!("unknown thinking level {level}"))?;
        let previous = self
            .sender
            .get_model_thinking_level()
            .map_err(|error| error.to_string())?;
        self.sender
            .set_model_thinking_level(wanted)
            .map_err(|error| error.to_string())?;
        *lock(&self.reasoning_restore) = match scope {
            ReasoningScope::Turn => Some((previous, false)),
            ReasoningScope::Session => None,
        };
        Ok(())
    }

    fn rename(&self, name: &str) -> Result<(), String> {
        self.sender
            .set_session_name(name)
            .map_err(|error| error.to_string())
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl State {
    fn store_for(&self, ctx: &ExtensionContext) -> Store {
        lock(&self.store)
            .get_or_insert_with(|| {
                Store::new(crate::store::default_root(&ctx.agent_dir, &|key| {
                    std::env::var(key).ok()
                }))
            })
            .clone()
    }

    fn stop(&self) {
        if let Some(poller) = lock(&self.poller).take() {
            poller.stop.store(true, Ordering::SeqCst);
            if let Some(store) = lock(&self.store).as_ref() {
                store.unregister(&poller.session_id);
            }
        }
    }

    fn start(&self, store: Store, ctx: &ExtensionContext) {
        let session_id = ctx.session_manager.session_id().to_owned();
        if lock(&self.poller)
            .as_ref()
            .is_some_and(|poller| poller.session_id == session_id)
        {
            return;
        }
        self.stop();
        let boot = std::env::var(BOOT_ENV)
            .ok()
            .filter(|token| !token.trim().is_empty())
            .and_then(|token| threads::take_boot(&store, &token).map(|spec| (token, spec)));
        if let Some(name) = boot.as_ref().and_then(|(_, spec)| spec.name.as_deref())
            && let Err(error) = self.sender.set_session_name(name)
        {
            maho_ext_api::diagnostic(&format!("gateway: cannot name the session: {error}"));
        }
        let endpoint = Endpoint {
            version: VERSION,
            session_id: session_id.clone(),
            name: self.sender.get_session_name().ok().flatten(),
            cwd: ctx.cwd.to_string_lossy().into_owned(),
            pid: std::process::id(),
            started_at: now(),
            alias: boot.as_ref().and_then(|(_, spec)| spec.alias.clone()),
            session_file: ctx
                .session_manager
                .session_file()
                .map(|path| path.to_string_lossy().into_owned()),
            turn: lock(&self.turn).clone(),
            model: ctx
                .model
                .as_ref()
                .map(|model| format!("{}/{}", model.provider, model.id)),
            reasoning: None,
        };
        if let Err(error) = store.register(&endpoint) {
            maho_ext_api::diagnostic(&format!("gateway: cannot register the session: {error}"));
            return;
        }
        if let Some((token, _)) = &boot
            && let Err(error) = threads::finish_boot(&store, token, &session_id)
        {
            maho_ext_api::diagnostic(&format!("gateway: cannot report the boot: {error}"));
        }
        let mut first_prompt = boot.and_then(|(_, spec)| spec.message);
        let stop = Arc::new(AtomicBool::new(false));
        *lock(&self.poller) = Some(Poller {
            session_id: session_id.clone(),
            stop: Arc::clone(&stop),
        });
        let sender = Arc::clone(&self.sender);
        let hop = Arc::clone(&self.hop);
        let interval = self.settings.poll;
        let wake = InboxWake::watch(&store.inbox_dir(&session_id));
        let handle = tokio::runtime::Handle::try_current().ok();
        let host = SessionControl {
            ctx: ctx.clone(),
            sender: Arc::clone(&self.sender),
            handle: handle.clone(),
            turn: Arc::clone(&self.turn),
            turn_started_ms: Arc::clone(&self.turn_started_ms),
            reasoning_restore: Arc::clone(&self.reasoning_restore),
        };
        let spawned = std::thread::Builder::new()
            .name("mhc-gateway".into())
            .spawn(move || {
                let _entered = handle.as_ref().map(tokio::runtime::Handle::enter);
                let receiver = Receiver::new();
                let send = |message, options| {
                    sender
                        .send_message(message, options)
                        .map_err(|error| error.to_string())
                };
                while !stop.load(Ordering::SeqCst) {
                    if let Some(prompt) = first_prompt.take()
                        && let Err(error) = sender.send_user_message(
                            UserMessageContent::Text(prompt),
                            SendUserMessageOptions::default(),
                        )
                    {
                        maho_ext_api::diagnostic(&format!(
                            "gateway: cannot send the first prompt: {error}"
                        ));
                    }
                    let outcome = receiver.poll_once(&store, &session_id, &send);
                    if let Some((_, last)) = outcome.delivered.last() {
                        hop.store(*last, Ordering::SeqCst);
                    }
                    control::apply_controls(&store, &session_id, &host);
                    wake.wait(interval);
                }
            });
        if let Err(error) = spawned {
            maho_ext_api::diagnostic(&format!("gateway: cannot start the inbox poller: {error}"));
        }
    }
}

impl State {
    fn update_own_endpoint(&self, change: impl FnOnce(&mut Endpoint)) {
        let Some(session_id) = lock(&self.poller)
            .as_ref()
            .map(|poller| poller.session_id.clone())
        else {
            return;
        };
        if let Some(store) = lock(&self.store).clone()
            && let Err(error) = store.update_endpoint(&session_id, change)
        {
            maho_ext_api::diagnostic(&format!(
                "gateway: cannot update the session record: {error}"
            ));
        }
    }

    fn turn_started(&self) {
        let turn = TurnState {
            id: uuid::Uuid::new_v4().simple().to_string(),
            running: true,
        };
        self.turn_started_ms.store(
            u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or_default(),
            Ordering::SeqCst,
        );
        *lock(&self.turn) = Some(turn.clone());
        if let Some((_, started)) = lock(&self.reasoning_restore).as_mut() {
            *started = true;
        }
        self.update_own_endpoint(|endpoint| endpoint.turn = Some(turn));
    }

    fn turn_ended(&self) {
        let turn = {
            let mut current = lock(&self.turn);
            if let Some(turn) = current.as_mut() {
                turn.running = false;
            }
            current.clone()
        };
        let restore = {
            let mut pending = lock(&self.reasoning_restore);
            match pending.take() {
                Some((level, true)) => Some(level),
                waiting => {
                    *pending = waiting;
                    None
                }
            }
        };
        if let Some(level) = restore
            && let Err(error) = self.sender.set_model_thinking_level(level)
        {
            maho_ext_api::diagnostic(&format!(
                "gateway: cannot restore the thinking level: {error}"
            ));
        }
        self.update_own_endpoint(|endpoint| endpoint.turn = turn);
    }

    fn thread_env(&self, ctx: &ExtensionContext) -> Result<ThreadEnv, ExtensionFailure> {
        let caller = ThreadCaller {
            session_id: ctx.session_manager.session_id().to_owned(),
            name: self.sender.get_session_name().ok().flatten(),
            cwd: ctx.cwd.clone(),
            hop: self.hop.load(Ordering::SeqCst),
            can_launch: receives_in(ctx.mode),
            permissions: launch_permissions(&self.sender.runtime)?,
        };
        let mut env = ThreadEnv::new(self.store_for(ctx), caller, self.settings.max_hops);
        env.launcher = self.launcher.clone();
        Ok(env)
    }
}

/// The permission system's flags (`maho-ext-permission-system`), passed on to started sessions.
const PERMISSION_PRESET_FLAG: &str = "permission-preset";
const PERMISSION_RULES_FLAG: &str = "permission";

/// The calling session's permission mode and tool exclusions, read live from its runtime when a
/// thread tool runs. Fails on a retired runtime rather than starting a session with no mode.
fn launch_permissions(runtime: &ExtensionRuntime) -> Result<LaunchPermissions, ExtensionFailure> {
    let exclude_tools = runtime.excluded_tool_names()?;
    let flags = runtime.flag_values();
    let text = |name: &str| match flags.get(name) {
        Some(FlagValue::String(value)) if !value.trim().is_empty() => Some(value.clone()),
        _ => None,
    };
    Ok(LaunchPermissions {
        preset: text(PERMISSION_PRESET_FLAG),
        rules: text(PERMISSION_RULES_FLAG),
        exclude_tools,
    })
}

fn definition(
    name: &str,
    label: &str,
    description: &str,
    parameters: serde_json::Value,
) -> ToolDefinition {
    let mut definition = ToolDefinition::new(
        name,
        description,
        parameters,
        Arc::new(|_| {
            Box::pin(async { Err(ToolError::Message("Extension context required".into())) })
        }),
    );
    label.clone_into(&mut definition.label);
    definition
}

fn to_result(outcome: ToolOutcome) -> AgentToolResult {
    let mut result = AgentToolResult::text(outcome.text);
    result.details = outcome.details;
    if outcome.is_error {
        result.is_error = Some(true);
    }
    result
}

/// Injects the external gateway's per-session rules before each agent start (rules are keyed by
/// session id and active only while `gateway.scopes` is non-empty).
fn register_rules(api: &mut ExtensionApi) {
    let injector: Arc<Mutex<Option<Arc<RulesInjector>>>> = Arc::new(Mutex::new(None));
    api.on(
        EventKind::BeforeAgentStart,
        Arc::new(move |event, ctx| {
            let injector = Arc::clone(&injector);
            Box::pin(async move {
                let ExtensionEvent::BeforeAgentStart(event) = event else {
                    return Ok(EventResult::None);
                };
                let loaded = maho_config::load_native_cached(&ctx.cwd, &maho_config::process_env());
                let scopes = scopes_from_view(Some(&loaded.view));
                if scopes.is_empty() {
                    return Ok(EventResult::None);
                }
                let injector = Arc::clone(lock(&injector).get_or_insert_with(|| {
                    Arc::new(RulesInjector::new(rules_db_path(&ctx.agent_dir)))
                }));
                let report = |message: &str| maho_ext_api::diagnostic(message);
                Ok(
                    match injector.inject(
                        &event.system_prompt,
                        ctx.session_manager.session_id(),
                        &scopes,
                        &report,
                    ) {
                        Some(system_prompt) => {
                            EventResult::BeforeAgentStart(BeforeAgentStartEventResult {
                                system_prompt: Some(system_prompt),
                                ..Default::default()
                            })
                        }
                        None => EventResult::None,
                    },
                )
            })
        }),
    );
}

impl Extension for GatewayExtension {
    fn register(&self, api: &mut ExtensionApi) {
        register_rules(api);
        let settings = self.settings.unwrap_or_else(|| Settings::load(&api.cwd));
        if !settings.enabled {
            return;
        }
        let state = Arc::new(State {
            store: Mutex::new(self.root.clone().map(Store::new)),
            settings,
            hop: Arc::new(AtomicU32::new(0)),
            poller: Mutex::new(None),
            sender: Arc::new(ExtensionApi::new(
                api.registered.clone(),
                api.profile.clone(),
                api.events.clone(),
                api.runtime.clone(),
            )),
            launcher: self.launcher.clone(),
            turn: Arc::new(Mutex::new(None)),
            turn_started_ms: Arc::new(AtomicU64::new(0)),
            reasoning_restore: Arc::new(Mutex::new(None)),
        });

        for name in THREAD_TOOL_NAMES {
            let (label, description, parameters) = crate::thread_schema::tool_spec(name);
            let mut tool = definition(name, label, description, parameters);
            tool.exposure = Some(ToolExposure::Eval);
            let tool_state = Arc::clone(&state);
            if let Err(error) = api.register_tool_with_extension_context(
                tool,
                Arc::new(move |_id, params, _signal, _update, ctx| {
                    let state = Arc::clone(&tool_state);
                    Box::pin(async move {
                        let env = state.thread_env(ctx)?;
                        Ok(to_result(threads::run(&env, name, &params).await))
                    })
                }),
            ) {
                maho_ext_api::diagnostic(&format!("gateway: {error}"));
            }
        }

        let turn_state = Arc::clone(&state);
        api.on(
            EventKind::AgentStart,
            Arc::new(move |_event, _ctx| {
                turn_state.turn_started();
                Box::pin(async { Ok(EventResult::None) })
            }),
        );
        let end_state = Arc::clone(&state);
        api.on(
            EventKind::AgentEnd,
            Arc::new(move |_event, _ctx| {
                end_state.turn_ended();
                Box::pin(async { Ok(EventResult::None) })
            }),
        );
        let model_state = Arc::clone(&state);
        api.on(
            EventKind::ModelSelect,
            Arc::new(move |event, _ctx| {
                if let ExtensionEvent::ModelSelect(select) = event {
                    let label = format!("{}/{}", select.model.provider, select.model.id);
                    model_state.update_own_endpoint(|endpoint| endpoint.model = Some(label));
                }
                Box::pin(async { Ok(EventResult::None) })
            }),
        );

        let list_state = Arc::clone(&state);
        let mut list = definition(
            LIST_TOOL,
            "Sessions",
            "List the other mhc sessions that are running now and can receive messages through the gateway (id, name, working directory, start time).",
            json!({"type": "object", "properties": {}}),
        );
        list.prompt_snippet = Some("List other running mhc sessions".into());
        if let Err(error) = api.register_tool_with_extension_context(
            list,
            Arc::new(move |_id, _params, _signal, _update, ctx| {
                let state = Arc::clone(&list_state);
                Box::pin(async move {
                    let store = state.store_for(ctx);
                    Ok(to_result(tools::list(
                        &store,
                        ctx.session_manager.session_id(),
                    )))
                })
            }),
        ) {
            maho_ext_api::diagnostic(&format!("gateway: {error}"));
        }

        let send_state = Arc::clone(&state);
        let mut send = definition(
            SEND_TOOL,
            "Send to session",
            "Send a message to another running mhc session (see session_list). The receiver sees it labelled with this session as the sender. mode `followUp` (default) queues it after the receiver's current turn; `steer` interrupts that turn.",
            json!({
                "type": "object",
                "properties": {
                    "to": {"type": "string", "description": "Target session: id, name, or unique id prefix (4+ characters)"},
                    "message": {"type": "string", "description": "The message text"},
                    "mode": {"type": "string", "enum": ["followUp", "steer"], "description": "Delivery mode (default followUp)"}
                },
                "required": ["to", "message"]
            }),
        );
        send.prompt_snippet = Some("Message another running mhc session".into());
        if let Err(error) = api.register_tool_with_extension_context(
            send,
            Arc::new(move |_id, params, _signal, _update, ctx| {
                let state = Arc::clone(&send_state);
                Box::pin(async move {
                    let store = state.store_for(ctx);
                    let caller = Caller {
                        session_id: ctx.session_manager.session_id().to_owned(),
                        name: state.sender.get_session_name().ok().flatten(),
                        hop: state.hop.load(Ordering::SeqCst),
                    };
                    Ok(to_result(tools::send(
                        &store,
                        &caller,
                        state.settings.max_hops,
                        &params,
                    )))
                })
            }),
        ) {
            maho_ext_api::diagnostic(&format!("gateway: {error}"));
        }

        let start_state = Arc::clone(&state);
        api.on(
            EventKind::SessionStart,
            Arc::new(move |_event, ctx| {
                let state = Arc::clone(&start_state);
                Box::pin(async move {
                    if receives_in(ctx.mode) {
                        let store = state.store_for(ctx);
                        state.start(store, ctx);
                    }
                    Ok(EventResult::None)
                })
            }),
        );

        let stop_state = Arc::clone(&state);
        api.on(
            EventKind::SessionShutdown,
            Arc::new(move |_event, _ctx| {
                let state = Arc::clone(&stop_state);
                Box::pin(async move {
                    state.stop();
                    Ok(EventResult::None)
                })
            }),
        );

        let input_state = state;
        api.on(
            EventKind::Input,
            Arc::new(move |event, _ctx| {
                if let ExtensionEvent::Input(input) = event
                    && input.source != InputSource::Extension
                {
                    input_state.hop.store(0, Ordering::SeqCst);
                }
                Box::pin(async { Ok(EventResult::None) })
            }),
        );
    }
}
