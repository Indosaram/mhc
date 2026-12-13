//! The `<builtin:onboarding>` extension: the tour flags, the session hooks that drive the tour,
//! the three `onboarding` tools, and the state and desktop RPCs (spec §4).

use maho_ext_api::{
    BeforeAgentStartEventResult, EventKind, EventResult, Extension, ExtensionApi, ExtensionContext,
    ExtensionEvent, ExtensionFailure, ExtensionFuture, ExtensionHandlerOptions, ExtensionMode,
    ExtensionRpcRequestHandler, ExtensionUi, ExtensionWidgetOptions, FlagType, FlagValue,
    InputDisposition, ModelRegistry, SessionKind, SessionManager, SessionReason, ToolDefinition,
    ToolError, ToolExecutionMode, ToolExposure, WidgetContent, WidgetPlacement,
};
use serde_json::{Map, Value};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::desktop::{self, Emitter};
use super::run::{
    Environment, HistorySettings, MessageSink, Tour, TourConfig, Welcome, unusable_end,
};
use super::scan::{ScanOptions, ScanReport, scan};
use super::state::{ProcessProbe, Snapshot, TourState, state_dir};
use super::text::{CONTEXT_TYPE, DISABLE_FLAG, ONBOARD_FLAG, WIDGET_KEY};
use super::tools::{
    self, FactApplier, MEMORY_APPLY_TOOL, SEARCH_GROUP, SESSION_HISTORY_TOOL, UNDERSTAND_TOOL,
    error_result, text_result,
};
use super::understand::{
    CandidateStore, ModelSource, Progress, RunControl, TourModel, UnderstandLimits, understand,
};

pub const STATE_GET_RPC: &str = "omo.onboarding.state.get";
pub const STATE_COMPLETE_RPC: &str = "omo.onboarding.state.complete";
pub const STATE_RESET_RPC: &str = "omo.onboarding.state.reset";

/// What the application hands the tour.
#[derive(Clone)]
pub struct TourSettings {
    pub agent_dir: PathBuf,
    pub skills_root: PathBuf,
    /// The scan template: transcript homes, mhc's session dir, excluded dirs, redaction.
    pub scan: ScanOptions,
    pub probe: ProcessProbe,
    /// `None` = memory is off; the apply tool then writes nothing.
    pub applier: Option<Arc<dyn FactApplier>>,
    /// `None` = no model can be reached; understanding is unavailable.
    pub models: Option<Arc<dyn ModelSource>>,
    pub history: HistorySettings,
    pub limits: UnderstandLimits,
    /// Where failures are reported (the session log); `None` falls back to stderr.
    pub log: Option<TourLog>,
}

/// Writes one record to the session log.
pub type TourLog = Arc<dyn Fn(&str, &Map<String, Value>) + Send + Sync>;
/// Session-log event name of the tour's failure records.
pub const LOG_EVENT: &str = "onboarding";

/// Process-wide tour state shared by every registration.
pub struct Shared {
    pub tour: Arc<Tour>,
    pub candidates: CandidateStore,
    pub applier: Option<Arc<dyn FactApplier>>,
    pub models: Option<Arc<dyn ModelSource>>,
    pub limits: UnderstandLimits,
    log: Option<TourLog>,
    scans: Mutex<VecDeque<Arc<ScanReport>>>,
    runs: Mutex<HashMap<String, RunControl>>,
    tool_scan: Mutex<Option<Arc<ScanReport>>>,
    registry: Mutex<Option<(Arc<dyn ModelRegistry>, PathBuf)>>,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Most desktop scan reports kept in memory; a long-lived host keeps only the newest ones.
pub const KEPT_SCANS: usize = 8;

impl Shared {
    /// Reports a failure that has no session context to the session log, so print and json
    /// modes keep stderr clean; a host without a log gets stderr.
    pub fn report_failure(&self, action: &str, error: &str) {
        match &self.log {
            Some(log) => {
                let mut record = Map::new();
                record.insert("action".to_owned(), Value::from(action));
                record.insert("error".to_owned(), Value::from(error));
                log(LOG_EVENT, &record);
            }
            None => maho_ext_api::diagnostic(&format!("onboarding {action}: {error}")),
        }
    }

    pub fn remember_scan(&self, report: ScanReport) {
        let mut scans = locked(&self.scans);
        scans.push_back(Arc::new(report));
        while scans.len() > KEPT_SCANS {
            scans.pop_front();
        }
    }

    pub fn scan_report(&self, scan_id: &str) -> Option<Arc<ScanReport>> {
        locked(&self.scans)
            .iter()
            .find(|report| report.scan_id == scan_id)
            .cloned()
    }

    pub fn track_run(&self, id: &str, control: RunControl) {
        locked(&self.runs).insert(id.to_owned(), control);
    }

    pub fn forget_run(&self, id: &str) {
        locked(&self.runs).remove(id);
    }

    pub fn run_control(&self, id: &str) -> Option<RunControl> {
        locked(&self.runs).get(id).cloned()
    }

    fn remember_registry(&self, registry: Arc<dyn ModelRegistry>, cwd: PathBuf) {
        *locked(&self.registry) = Some((registry, cwd));
    }

    /// Resolves `provider/model` against the latest session's model registry.
    ///
    /// # Errors
    /// No session has started yet, no model source is configured, or the model is unknown.
    pub fn resolve_model(&self, model: &str) -> Result<Arc<dyn TourModel>, String> {
        let Some(models) = &self.models else {
            return Err("No model can be reached from here.".to_owned());
        };
        let Some((registry, cwd)) = locked(&self.registry).clone() else {
            return Err("No session has started yet.".to_owned());
        };
        models.resolve(registry, model, &cwd)
    }

    /// The understand tool's scan: run once per process; only a success is kept.
    async fn tool_scan(&self) -> Option<Arc<ScanReport>> {
        let cached = locked(&self.tool_scan).clone();
        if let Some(report) = cached {
            return Some(report);
        }
        let options = self.tour.config.scan.clone();
        let scan_id = format!("tui-{}", uuid::Uuid::new_v4());
        let report = tokio::task::spawn_blocking(move || scan(&scan_id, &options))
            .await
            .ok()?;
        let report = Arc::new(report);
        *locked(&self.tool_scan) = Some(Arc::clone(&report));
        Some(report)
    }
}

/// The onboarding tour extension.
#[derive(Clone)]
pub struct TourExtension {
    shared: Arc<Shared>,
}

impl TourExtension {
    pub fn new(settings: TourSettings) -> Self {
        let state = TourState::new(state_dir(&settings.agent_dir), settings.probe);
        let tour = Tour::new(TourConfig {
            state,
            skills_root: settings.skills_root,
            scan: settings.scan,
            history: settings.history,
        });
        Self {
            shared: Arc::new(Shared {
                tour: Arc::new(tour),
                candidates: CandidateStore::default(),
                applier: settings.applier,
                models: settings.models,
                limits: settings.limits,
                log: settings.log,
                scans: Mutex::default(),
                runs: Mutex::default(),
                tool_scan: Mutex::default(),
                registry: Mutex::default(),
            }),
        }
    }

    pub fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }
}

struct UiWelcome<'a>(&'a dyn ExtensionUi);

impl Welcome for UiWelcome<'_> {
    fn show(&self, line: Option<&str>) {
        self.0.set_widget(
            WIDGET_KEY,
            line.map(|line| WidgetContent::Lines(vec![line.to_owned()])),
            ExtensionWidgetOptions {
                placement: WidgetPlacement::BelowEditor,
                actions: None,
            },
        );
    }
}

fn flag(api: &ExtensionApi, name: &str) -> bool {
    matches!(api.get_flag(name), Some(FlagValue::Boolean(true)))
}

fn environment(api: &ExtensionApi, ctx: &ExtensionContext) -> Environment {
    Environment {
        eligible: ctx.has_ui
            && matches!(api.profile.session_kind, SessionKind::Interactive)
            && !flag(api, DISABLE_FLAG),
        tui: matches!(ctx.mode, ExtensionMode::Tui),
        onboard_flag: flag(api, ONBOARD_FLAG),
    }
}

/// Whether the current branch holds the tour's context message. Walks back from the leaf and
/// stops at the newest one, so only the entries after it are copied.
// PERF-DIVERGENCE(omo onboarding before_agent_start): upstream scans a copy of the whole branch;
// the port asks `get_branch_tail` for the suffix up to the newest context message, the same branch
// `get_branch()` returns.
fn branch_has_context(session: &dyn SessionManager) -> bool {
    let mut found = false;
    session.get_branch_tail(0, &mut |data: &Value| {
        found = data.get("customType").and_then(Value::as_str) == Some(CONTEXT_TYPE);
        found
    });
    found
}

fn report(shared: &Shared, ctx: &ExtensionContext, message: &str) {
    match &ctx.logger {
        Some(logger) => logger.warn(message, None),
        None => shared.report_failure("warning", message),
    }
}

fn definition(name: &str, label: &str, description: &str, parameters: Value) -> ToolDefinition {
    let mut definition = ToolDefinition::new(
        name,
        description,
        parameters,
        Arc::new(|_| {
            Box::pin(async { Err(ToolError::Message("Extension context required".into())) })
        }),
    );
    definition.label = label.to_owned();
    definition.exposure = Some(ToolExposure::Search);
    definition.search_text = Some(description.to_owned());
    definition.search_keywords = Some(vec![
        "onboarding".to_owned(),
        "tour".to_owned(),
        "history".to_owned(),
    ]);
    definition.search_group = Some(SEARCH_GROUP.to_owned());
    definition.allow_lazy_activation = Some(true);
    definition.execution_mode = Some(ToolExecutionMode::Sequential);
    definition
}

fn register_tools(api: &mut ExtensionApi, shared: &Arc<Shared>, sink: &MessageSink) {
    let history = Arc::clone(shared);
    let registered = api.register_tool_with_extension_context(
        definition(
            SESSION_HISTORY_TOOL,
            "Onboarding: session history",
            "List the projects and recent sessions the person had with other coding agents \
             (Claude Code, Codex) and mhc. Read-only; no network, no model.",
            tools::session_history_schema(),
        ),
        Arc::new(move |_id, params, _signal, _update, _ctx| {
            let shared = Arc::clone(&history);
            Box::pin(async move {
                let checked = match tools::history_params(&params) {
                    Ok(checked) => checked,
                    Err(reason) => return Ok(error_result(reason, Value::Null)),
                };
                let mut options = shared.tour.config.scan.clone();
                options.workspace_root = checked.workspace_root;
                if let Some(days) = checked.recent_days {
                    options.window_days = days;
                }
                let state_dir = shared.tour.config.state.dir().to_path_buf();
                let scan_id = format!("tui-{}", uuid::Uuid::new_v4());
                let result = tokio::task::spawn_blocking(move || {
                    tools::session_history_result(&state_dir, &scan(&scan_id, &options))
                })
                .await;
                Ok(result.unwrap_or_else(|error| {
                    error_result(format!("The session scan failed: {error}"), Value::Null)
                }))
            })
        }),
    );
    report_registration(shared, registered);

    let understanding = Arc::clone(shared);
    let history_sink = sink.clone();
    let registered = api.register_tool_with_extension_context(
        definition(
            UNDERSTAND_TOOL,
            "Onboarding: understand sessions",
            "Ask a model to propose durable facts about the person and their projects from the \
             scanned session digests. Needs the person's consent first: the digests go to the \
             model provider. Nothing is saved.",
            tools::understand_schema(),
        ),
        Arc::new(move |_id, params, signal, _update, ctx| {
            let shared = Arc::clone(&understanding);
            let history_sink = history_sink.clone();
            Box::pin(async move {
                let checked = match tools::understand_params(&params) {
                    Ok(checked) => checked,
                    Err(reason) => return Ok(error_result(reason, Value::Null)),
                };
                // Consent given inside a tour run: only now may the transcript history go out.
                shared
                    .tour
                    .history_consented(ctx.session_manager.session_id(), &history_sink);
                let Some(model) = checked.model.or_else(|| {
                    ctx.model
                        .as_ref()
                        .map(|model| format!("{}/{}", model.provider, model.id))
                }) else {
                    return Ok(error_result(
                        "No model is selected; pass model as provider/model.",
                        Value::Null,
                    ));
                };
                let Some(models) = shared.models.clone() else {
                    return Ok(error_result(
                        "No model can be reached from here.",
                        Value::Null,
                    ));
                };
                let model = match models.resolve(Arc::clone(&ctx.model_registry), &model, &ctx.cwd)
                {
                    Ok(model) => model,
                    Err(reason) => return Ok(error_result(reason, Value::Null)),
                };
                let Some(report) = shared.tool_scan().await else {
                    return Ok(error_result(
                        "The session scan failed; continue with what is already visible.",
                        Value::Null,
                    ));
                };
                let control = RunControl::default();
                let watcher = signal.map(|signal| {
                    let control = control.clone();
                    tokio::spawn(async move {
                        signal.cancelled().await;
                        control.stop();
                    })
                });
                let id = format!("u-{}", uuid::Uuid::new_v4());
                let result = understand(
                    id.clone(),
                    &report.digests,
                    model.as_ref(),
                    shared.limits,
                    &control,
                    &|_: usize, _: Progress| {},
                )
                .await;
                if let Some(watcher) = watcher {
                    watcher.abort();
                }
                if !result.fallback {
                    shared.candidates.insert(&id, result.candidates.clone());
                }
                Ok(text_result(result.render(), result.details()))
            })
        }),
    );
    report_registration(shared, registered);

    let applying = Arc::clone(shared);
    let registered = api.register_tool_with_extension_context(
        definition(
            MEMORY_APPLY_TOOL,
            "Onboarding: save chosen facts",
            "Save the candidate facts the person picked from onboarding_understand to long-term \
             memory, in one commit.",
            tools::memory_apply_schema(),
        ),
        Arc::new(move |_id, params, _signal, _update, ctx| {
            let shared = Arc::clone(&applying);
            let session_id = ctx.session_manager.session_id().to_owned();
            let cwd = ctx.cwd.clone();
            Box::pin(async move {
                let result = tokio::task::spawn_blocking(move || {
                    tools::memory_apply(
                        &params,
                        &shared.candidates,
                        shared.applier.as_deref(),
                        &session_id,
                        &cwd,
                    )
                })
                .await;
                Ok(result.unwrap_or_else(|error| {
                    error_result(format!("Not written: {error}"), Value::Null)
                }))
            })
        }),
    );
    report_registration(shared, registered);
}

fn report_registration(shared: &Shared, registered: Result<(), ExtensionFailure>) {
    if let Err(error) = registered {
        shared.report_failure("register", &error.message);
    }
}

fn handler<F>(handler: F) -> ExtensionRpcRequestHandler
where
    F: Fn(Value) -> ExtensionFuture<'static, Value> + Send + Sync + 'static,
{
    Arc::new(handler)
}

fn state_handler(
    shared: &Arc<Shared>,
    action: fn(&Tour) -> Result<Snapshot, String>,
) -> ExtensionRpcRequestHandler {
    let shared = Arc::clone(shared);
    handler(move |_input| {
        let shared = Arc::clone(&shared);
        Box::pin(async move {
            action(&shared.tour)
                .map(|snapshot| snapshot.to_json())
                .map_err(ExtensionFailure::new)
        })
    })
}

fn register_rpcs(api: &mut ExtensionApi, shared: &Arc<Shared>, emit: &Emitter) {
    report_registration(
        shared,
        api.rpc_handle(
            STATE_GET_RPC,
            state_handler(shared, |tour| Ok(tour.snapshot())),
        ),
    );
    report_registration(
        shared,
        api.rpc_handle(
            STATE_COMPLETE_RPC,
            state_handler(shared, Tour::mark_complete),
        ),
    );
    report_registration(
        shared,
        api.rpc_handle(STATE_RESET_RPC, state_handler(shared, Tour::reset)),
    );

    let (scanning, scan_events) = (Arc::clone(shared), Arc::clone(emit));
    report_registration(
        shared,
        api.rpc_handle(
            desktop::SCAN_RPC,
            handler(move |input| {
                let value = desktop::start_scan(&scanning, &input, Arc::clone(&scan_events));
                Box::pin(async move { Ok(value) })
            }),
        ),
    );
    let applying = Arc::clone(shared);
    report_registration(
        shared,
        api.rpc_handle(
            desktop::APPLY_RPC,
            handler(move |input| {
                let value = desktop::apply(&applying, &input);
                Box::pin(async move { Ok(value) })
            }),
        ),
    );
    let (understanding, understand_events) = (Arc::clone(shared), Arc::clone(emit));
    report_registration(
        shared,
        api.rpc_handle(
            desktop::UNDERSTAND_RPC,
            handler(move |input| {
                let value = desktop::start_understand(
                    &understanding,
                    &input,
                    Arc::clone(&understand_events),
                );
                Box::pin(async move { Ok(value) })
            }),
        ),
    );
    let skipping = Arc::clone(shared);
    report_registration(
        shared,
        api.rpc_handle(
            desktop::UNDERSTAND_SKIP_RPC,
            handler(move |input| {
                let value = desktop::control_understand(&skipping, &input, false);
                Box::pin(async move { Ok(value) })
            }),
        ),
    );
    let stopping = Arc::clone(shared);
    report_registration(
        shared,
        api.rpc_handle(
            desktop::UNDERSTAND_STOP_RPC,
            handler(move |input| {
                let value = desktop::control_understand(&stopping, &input, true);
                Box::pin(async move { Ok(value) })
            }),
        ),
    );
    let listing = Arc::clone(shared);
    report_registration(
        shared,
        api.rpc_handle(
            desktop::PROJECTS_RPC,
            handler(move |input| {
                let shared = Arc::clone(&listing);
                Box::pin(async move { Ok(desktop::projects(shared, input).await) })
            }),
        ),
    );
    let (sessions, session_events) = (Arc::clone(shared), Arc::clone(emit));
    report_registration(
        shared,
        api.rpc_handle(
            desktop::SESSIONS_RPC,
            handler(move |input| {
                let value = desktop::start_sessions(&sessions, &input, Arc::clone(&session_events));
                Box::pin(async move { Ok(value) })
            }),
        ),
    );
}

impl Extension for TourExtension {
    fn register(&self, api: &mut ExtensionApi) {
        // help.txt lists --onboard itself, so the registry entry stays out of the extension list.
        api.register_flag_hidden(
            ONBOARD_FLAG,
            FlagType::Boolean {
                default: Some(false),
            },
            Some("Start the guided tour of mhc in this session".to_owned()),
        );
        // A legacy OmO switch name: accepted on the command line, never advertised.
        api.register_flag_hidden(
            DISABLE_FLAG,
            FlagType::Boolean {
                default: Some(false),
            },
            Some("Turn the onboarding tour off".to_owned()),
        );
        let handle = Arc::new(ExtensionApi::new(
            api.registered.clone(),
            api.profile.clone(),
            api.events.clone(),
            api.runtime.clone(),
        ));
        let sink: MessageSink = {
            let handle = Arc::clone(&handle);
            Arc::new(move |message, options| {
                handle
                    .send_message(message, options)
                    .map_err(|error| error.message)
            })
        };
        let emit: Emitter = {
            let (handle, reporter) = (Arc::clone(&handle), Arc::clone(&self.shared));
            Arc::new(move |name: &str, data: Value| {
                if let Err(error) = handle.rpc_emit(name, &data) {
                    reporter.report_failure(name, &error.message);
                }
            })
        };
        let shared = &self.shared;
        register_tools(api, shared, &sink);
        register_rpcs(api, shared, &emit);

        let (on_start, flags, start_sink) = (Arc::clone(shared), Arc::clone(&handle), sink.clone());
        api.on(
            EventKind::SessionStart,
            Arc::new(move |event, ctx| {
                let (shared, flags, sink) = (
                    Arc::clone(&on_start),
                    Arc::clone(&flags),
                    start_sink.clone(),
                );
                Box::pin(async move {
                    shared.remember_registry(Arc::clone(&ctx.model_registry), ctx.cwd.clone());
                    let ExtensionEvent::SessionStart(start) = event else {
                        return Ok(EventResult::None);
                    };
                    if start.sizes_only || !matches!(start.reason, SessionReason::Startup) {
                        return Ok(EventResult::None);
                    }
                    let env = environment(&flags, ctx);
                    shared
                        .tour
                        .session_start(
                            env,
                            ctx.session_manager.session_id(),
                            &UiWelcome(ctx.ui.as_ref()),
                            &sink,
                        )
                        .map_err(ExtensionFailure::new)?;
                    Ok(EventResult::None)
                })
            }),
        );

        let (on_prompt, flags) = (Arc::clone(shared), Arc::clone(&handle));
        api.on_with_options(
            EventKind::BeforeAgentStart,
            Arc::new(move |event, ctx| {
                let (shared, flags) = (Arc::clone(&on_prompt), Arc::clone(&flags));
                Box::pin(async move {
                    let ExtensionEvent::BeforeAgentStart(start) = event else {
                        return Ok(EventResult::None);
                    };
                    let env = environment(&flags, ctx);
                    if start.trigger != "prompt" || !env.eligible {
                        return Ok(EventResult::None);
                    }
                    let message = shared.tour.before_agent_start(
                        env,
                        &start.trigger,
                        start.preview,
                        ctx.session_manager.session_id(),
                        &|| branch_has_context(ctx.session_manager.as_ref()),
                        &UiWelcome(ctx.ui.as_ref()),
                    );
                    Ok(message.map_or(EventResult::None, |message| {
                        EventResult::BeforeAgentStart(BeforeAgentStartEventResult {
                            message: Some(message),
                            ..BeforeAgentStartEventResult::default()
                        })
                    }))
                })
            }),
            ExtensionHandlerOptions {
                preview_safe: true,
                ..ExtensionHandlerOptions::default()
            },
        );

        let on_agent_start = Arc::clone(shared);
        api.on(
            EventKind::AgentStart,
            Arc::new(move |_event, ctx| {
                let shared = Arc::clone(&on_agent_start);
                Box::pin(async move {
                    shared.tour.agent_start(ctx.session_manager.session_id());
                    Ok(EventResult::None)
                })
            }),
        );

        let (on_end, flags) = (Arc::clone(shared), Arc::clone(&handle));
        api.on(
            EventKind::AgentEnd,
            Arc::new(move |event, ctx| {
                let (shared, flags) = (Arc::clone(&on_end), Arc::clone(&flags));
                Box::pin(async move {
                    let ExtensionEvent::AgentEnd {
                        messages,
                        aborted,
                        will_retry,
                        ..
                    } = event
                    else {
                        return Ok(EventResult::None);
                    };
                    if !shared.tour.has_pending_run() {
                        return Ok(EventResult::None);
                    }
                    let messages: Vec<Value> = messages
                        .iter()
                        .filter_map(|message| serde_json::to_value(message).ok())
                        .collect();
                    let unusable = unusable_end(&messages, aborted.unwrap_or(false));
                    shared
                        .tour
                        .agent_end(
                            ctx.session_manager.session_id(),
                            unusable,
                            will_retry.unwrap_or(false),
                            environment(&flags, ctx),
                            &UiWelcome(ctx.ui.as_ref()),
                        )
                        .map_err(ExtensionFailure::new)?;
                    Ok(EventResult::None)
                })
            }),
        );

        let (on_settled, flags) = (Arc::clone(shared), Arc::clone(&handle));
        api.on(
            EventKind::AgentSettled,
            Arc::new(move |_event, ctx| {
                let (shared, flags) = (Arc::clone(&on_settled), Arc::clone(&flags));
                Box::pin(async move {
                    let warning = shared
                        .tour
                        .agent_settled(
                            ctx.session_manager.session_id(),
                            environment(&flags, ctx),
                            &UiWelcome(ctx.ui.as_ref()),
                        )
                        .map_err(ExtensionFailure::new)?;
                    if let Some(warning) = warning {
                        report(&shared, ctx, &warning);
                    }
                    Ok(EventResult::None)
                })
            }),
        );

        let (on_input, flags) = (Arc::clone(shared), Arc::clone(&handle));
        api.on(
            EventKind::InputDisposition,
            Arc::new(move |event, ctx| {
                let (shared, flags) = (Arc::clone(&on_input), Arc::clone(&flags));
                Box::pin(async move {
                    if let ExtensionEvent::InputDisposition {
                        disposition: InputDisposition::Rejected,
                        ..
                    } = event
                    {
                        shared
                            .tour
                            .input_rejected(
                                ctx.session_manager.session_id(),
                                environment(&flags, ctx),
                                &UiWelcome(ctx.ui.as_ref()),
                            )
                            .map_err(ExtensionFailure::new)?;
                    }
                    Ok(EventResult::None)
                })
            }),
        );

        for kind in [EventKind::SessionAbort, EventKind::SessionShutdown] {
            let (on_close, flags) = (Arc::clone(shared), Arc::clone(&handle));
            api.on(
                kind,
                Arc::new(move |_event, ctx| {
                    let (shared, flags) = (Arc::clone(&on_close), Arc::clone(&flags));
                    Box::pin(async move {
                        shared
                            .tour
                            .session_ended(
                                ctx.session_manager.session_id(),
                                environment(&flags, ctx),
                                &UiWelcome(ctx.ui.as_ref()),
                            )
                            .map_err(ExtensionFailure::new)?;
                        Ok(EventResult::None)
                    })
                }),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_ext_api::{SessionEntry, ToolSessionManager};
    use serde_json::json;
    use std::path::Path;

    struct Branch(Vec<SessionEntry>);

    impl ToolSessionManager for Branch {
        fn session_id(&self) -> &str {
            "s1"
        }
        fn session_file(&self) -> Option<&Path> {
            None
        }
    }

    impl SessionManager for Branch {
        fn get_entries(&self) -> Vec<SessionEntry> {
            self.0.clone()
        }
        fn get_branch(&self) -> Vec<SessionEntry> {
            self.0.clone()
        }
        fn get_leaf_id(&self) -> Option<String> {
            self.0.last().map(|entry| entry.id.clone())
        }
        fn get_session_name(&self) -> Option<String> {
            None
        }
    }

    fn entry(index: usize, data: Value) -> SessionEntry {
        SessionEntry {
            id: format!("e{index}"),
            parent_id: index.checked_sub(1).map(|parent| format!("e{parent}")),
            timestamp: String::new(),
            kind: data["type"].as_str().unwrap_or_default().to_owned(),
            data,
        }
    }

    fn old_branch_has_context(session: &dyn SessionManager) -> bool {
        session
            .get_branch()
            .iter()
            .any(|entry| entry.data.get("customType").and_then(Value::as_str) == Some(CONTEXT_TYPE))
    }

    #[test]
    fn the_tail_walk_answers_like_the_full_branch_scan() {
        let context = json!({"type": "custom_message", "customType": CONTEXT_TYPE});
        let other = json!({"type": "custom_message", "customType": "other"});
        let user = json!({"type": "message", "message": {"role": "user", "content": "hi"}});
        let odd = json!({"type": "custom", "customType": 7});
        let shapes: Vec<Vec<&Value>> = vec![
            vec![],
            vec![&user],
            vec![&user, &other, &odd],
            vec![&context],
            vec![&context, &user, &user],
            vec![&user, &context, &other],
            vec![&user, &other, &context],
            vec![&context, &user, &context, &user],
        ];
        for (index, shape) in shapes.into_iter().enumerate() {
            let branch = Branch(
                shape
                    .into_iter()
                    .enumerate()
                    .map(|(position, data)| entry(position, data.clone()))
                    .collect(),
            );
            assert_eq!(
                branch_has_context(&branch),
                old_branch_has_context(&branch),
                "case {index}"
            );
        }
    }
}
