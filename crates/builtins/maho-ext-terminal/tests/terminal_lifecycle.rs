//! Terminal persistence lifecycle binding (upstream `adoptPersistedTerminalState` +
//! `suspendAndFlushManifest`): the extension acquires the session lease from the host-exposed
//! session dir on a non-reload start, restores the manifest while it owns the lease, and
//! records + releases on shutdown.
use maho_ext_api::*;
use maho_ext_terminal::extension_state::FirstMonitorSync;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

struct Session {
    dir: PathBuf,
    id: &'static str,
}
impl ToolSessionManager for Session {
    fn session_id(&self) -> &str {
        self.id
    }
    fn session_file(&self) -> Option<&Path> {
        None
    }
}
impl SessionManager for Session {
    fn get_entries(&self) -> Vec<SessionEntry> {
        vec![]
    }
    fn get_branch(&self) -> Vec<SessionEntry> {
        vec![]
    }
    fn get_leaf_id(&self) -> Option<String> {
        None
    }
    fn get_session_name(&self) -> Option<String> {
        None
    }
    fn get_session_dir(&self) -> Option<PathBuf> {
        Some(self.dir.clone())
    }
}
struct Registry;
impl ModelRegistry for Registry {
    fn get_all(&self) -> Vec<Model> {
        vec![]
    }
    fn get_available(&self) -> Vec<Model> {
        vec![]
    }
    fn find(&self, _: &str, _: &str) -> Option<Model> {
        None
    }
    fn has_configured_auth(&self, _: &Model) -> bool {
        false
    }
    fn get_api_key_for_provider<'a>(&'a self, _: &'a str) -> ExtensionFuture<'a, Option<String>> {
        Box::pin(async { Ok(None) })
    }
}
struct Ui;
impl ExtensionUi for Ui {
    fn select<'a>(
        &'a self,
        _: &'a str,
        _: &'a [String],
        _: ExtensionUiDialogOptions,
    ) -> UiFuture<'a, Option<String>> {
        Box::pin(async { None })
    }
    fn confirm<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: ExtensionUiDialogOptions,
    ) -> UiFuture<'a, bool> {
        Box::pin(async { false })
    }
    fn input<'a>(
        &'a self,
        _: &'a str,
        _: Option<&'a str>,
        _: ExtensionUiDialogOptions,
    ) -> UiFuture<'a, Option<String>> {
        Box::pin(async { None })
    }
    fn notify(&self, _: &str, _: NotificationType) {}
    fn set_status(&self, _: &str, _: Option<&str>) {}
    fn set_widget(&self, _: &str, _: Option<WidgetContent>, _: ExtensionWidgetOptions) {}
    fn set_header(&self, _: Option<ComponentFactory>) {}
    fn set_footer(&self, _: Option<ComponentFactory>) {}
    fn set_title(&self, _: &str) {}
    fn paste_to_editor(&self, _: &str) {}
    fn set_editor_text(&self, _: &str) {}
    fn get_editor_text(&self) -> String {
        String::new()
    }
    fn custom(&self, _: ComponentFactory, _: CustomUiOptions) -> ExtensionFuture<'_, JsonValue> {
        Box::pin(async { Err("unavailable".into()) })
    }
    fn theme(&self) -> Theme {
        Theme::default()
    }
}
fn context(dir: &Path) -> ExtensionContext {
    ExtensionContext {
        ui: Arc::new(Ui),
        // Rpc: a long-lived host. A one-shot print/json turn keeps no durable terminal state.
        mode: ExtensionMode::Rpc,
        has_ui: false,
        cwd: dir.into(),
        agent_dir: dir.into(),
        session_manager: Arc::new(Session {
            dir: dir.into(),
            id: "terminal-lifecycle",
        }),
        model_registry: Arc::new(Registry),
        model: None,
        thinking_level: None,
        service_tier: None,
        effective_service_tier: None,
        scoped_models: vec![],
        goal_store_file: None,
        loaded_extension_paths: vec![],
        signal: None,
        steering_signal: None,
        is_idle_fn: Arc::new(|| true),
        wait_for_idle_fn: Arc::new(|| Box::pin(async {})),
        is_project_trusted_fn: Arc::new(|| true),
        is_compacting_fn: Arc::new(|| false),
        get_system_prompt_fn: Arc::new(String::new),
        get_system_prompt_options_fn: Arc::new(BuildSystemPromptOptions::default),
        registered_mcp_servers: vec![],
        update_tool_hook_status: None,
        idle_coordinator: None,
        logger: None,
        defer_macrotask: None,
        compaction_signal: Default::default(),
    }
}
/// Minimal host-side session actions so the extension's `session_start` toolset handler resolves.
/// Production binds these through `AgentSession` before any `session_start` is dispatched; the test
/// api must supply them or the handler's `get_active_tools`/`set_active_tools` calls fail closed.
struct SessionActions;
impl ExtensionSessionActions for SessionActions {
    fn set_session_name(&self, _: &str) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn get_session_name(&self) -> Result<Option<String>, ExtensionFailure> {
        Ok(None)
    }
    fn set_label(&self, _: &str, _: Option<&str>) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn execute_tool<'a>(
        &'a self,
        name: &'a str,
        _: JsonValue,
        _: ExecuteToolOptions,
    ) -> ExecuteToolFuture<'a> {
        Box::pin(async move {
            Err(ExecuteToolError {
                code: ExecuteToolErrorCode::UnknownTool,
                tool_name: name.into(),
                message: "unused".into(),
                active_tools: vec![],
            })
        })
    }
    fn get_active_tools(&self) -> Result<Vec<String>, ExtensionFailure> {
        Ok(vec![])
    }
    fn set_active_tools(&self, _: Vec<String>) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn refresh_tools(&self) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn register_removed_tool_hint(&self, _: &str, _: &str) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn register_lazy_tool_activator(&self, _: LazyToolActivator) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn get_commands(&self) -> Result<Vec<SlashCommandInfo>, ExtensionFailure> {
        Ok(vec![])
    }
    fn set_model(&self, _: Model) -> ExtensionFuture<'_, bool> {
        Box::pin(async { Ok(false) })
    }
    fn get_thinking_level(&self) -> Result<ThinkingLevel, ExtensionFailure> {
        Ok(ThinkingLevel::Medium)
    }
    fn set_thinking_level(&self, _: ThinkingLevel) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn set_session_model(&self, _: Model) -> ExtensionFuture<'_, bool> {
        Box::pin(async { Ok(false) })
    }
    fn set_session_thinking_level(&self, _: ThinkingLevel) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn set_session_fast_mode(&self, _: bool) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn exec<'a>(
        &'a self,
        _: &'a str,
        _: &'a [String],
        _: &'a Path,
        _: ExecOptions,
    ) -> ExtensionFuture<'a, ExecResult> {
        Box::pin(async { Err("unused".into()) })
    }
}
fn api(dir: &Path) -> ExtensionApi {
    api_with_first_sync(dir).0
}
/// [`api`] plus the signal of the telemetry handler's first manifest sync, for [`start_settling`].
fn api_with_first_sync(dir: &Path) -> (ExtensionApi, FirstMonitorSync) {
    let runtime = ExtensionRuntime::default();
    runtime.bind_session_actions(Arc::new(SessionActions));
    let mut api = ExtensionApi::new(
        LoadedExtension::new("terminal", dir.into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        runtime,
    );
    let first_sync =
        maho_ext_terminal::extension::TerminalExtension.register_with_first_sync(&mut api);
    (api, first_sync)
}
fn session_start(reason: SessionReason) -> ExtensionEvent {
    ExtensionEvent::SessionStart(SessionStartEvent {
        sizes_only: false,
        reason,
        initial_model_provenance: None,
        previous_session_file: None,
        attended: None,
    })
}
async fn start(api: &ExtensionApi, ctx: &ExtensionContext, reason: SessionReason) {
    let mut event = session_start(reason);
    for handler in &api.registered.handlers[&EventKind::SessionStart] {
        handler(&mut event, ctx)
            .await
            .expect("session start handler");
    }
}
/// [`start`] that lets the telemetry handler's task finish its first manifest sync before the next
/// handler runs. That task syncs the manifest from the live monitors and drops every recorded
/// watch that has none. Left to the runtime, its first run lands wherever the scheduler next
/// yields, which can be after the lifecycle handler recorded a queued spec that has no live watch
/// behind it. Awaiting the task's own completion signal right after the handler that spawned it
/// runs that first sync while no lifecycle is installed, so it cannot drop the spec. The wait is
/// bounded: a task that never gets there fails the test instead of hanging it.
async fn start_settling(
    api: &ExtensionApi,
    first_sync: &FirstMonitorSync,
    ctx: &ExtensionContext,
    reason: SessionReason,
) {
    let mut event = session_start(reason);
    for handler in &api.registered.handlers[&EventKind::SessionStart] {
        handler(&mut event, ctx)
            .await
            .expect("session start handler");
        tokio::time::timeout(std::time::Duration::from_secs(10), first_sync.settled())
            .await
            .expect("the telemetry task did not finish its first manifest sync within 10s");
    }
}
async fn shutdown(api: &ExtensionApi, ctx: &ExtensionContext, reason: SessionReason) {
    let mut event = ExtensionEvent::SessionShutdown(SessionShutdownEvent {
        reason,
        target_session_file: None,
        signal: None,
    });
    for handler in &api.registered.handlers[&EventKind::SessionShutdown] {
        handler(&mut event, ctx).await.expect("shutdown handler");
    }
}
fn encoded() -> String {
    maho_core::session_sidecar_store::encoded_session_id("terminal-lifecycle")
}
fn state_dir(dir: &Path) -> PathBuf {
    dir.join("extensions/terminal")
}

/// A manifest on disk for session `id` with nothing in it: a start finds something to restore, so
/// it acquires the lease at once instead of waiting for the first durable need.
fn seed_manifest(dir: &Path, id: &str) {
    let encoded = maho_core::session_sidecar_store::encoded_session_id(id);
    std::fs::create_dir_all(state_dir(dir)).expect("create fixture state directory");
    std::fs::write(
        state_dir(dir).join(format!("{encoded}.json")),
        serde_json::json!({"version":1,"sessionId":id,"monitors":[],"backgroundSessions":[],"updatedAt":0})
            .to_string(),
    )
    .expect("seed fixture manifest");
}

/// The registered monitor tool of `api`.
fn monitor_tool(api: &ExtensionApi) -> &maho_tools::definition::ToolDefinition {
    &api.registered
        .tools
        .iter()
        .find(|tool| tool.definition.name == "monitor")
        .expect("monitor tool")
        .definition
}

/// terminal-lazy-persistence.test.ts: a session that never registers anything leaves no terminal
/// state files at all.
#[tokio::test]
async fn a_session_that_registers_nothing_leaves_no_terminal_state() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context_for(dir.path(), "terminal-lazy-nothing");
    let api = api(dir.path());
    start(&api, &ctx, SessionReason::Startup).await;
    assert!(!state_dir(dir.path()).exists(), "no lease at start");
    shutdown(&api, &ctx, SessionReason::Quit).await;
    assert!(!state_dir(dir.path()).exists(), "nothing written at quit");
}

/// monitor.ts:198-215: a create refused by the pure checks (two sources, or wakes_per_hour on a
/// non-command watch) binds no persistence: no lease, no manifest, no state dir.
#[tokio::test]
async fn an_invalid_monitor_create_writes_no_terminal_state() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context_for(dir.path(), "terminal-lazy-invalid");
    let api = api(dir.path());
    start(&api, &ctx, SessionReason::Startup).await;
    for params in [
        serde_json::json!({"description":"both","command":"cat","path":"file","persistent":true}),
        serde_json::json!({"description":"paced rpc","target":"all","persistent":true,"wakes_per_hour":12}),
    ] {
        (monitor_tool(&api).execute)(maho_tools::definition::ToolCall {
            id: "invalid",
            params,
            signal: Default::default(),
            on_update: None,
            context: None,
        })
        .await
        .expect_err("refused before persistence");
        assert!(
            !state_dir(dir.path()).exists(),
            "a refused create binds no persistence"
        );
    }
    shutdown(&api, &ctx, SessionReason::Quit).await;
    assert!(!state_dir(dir.path()).exists());
}

/// terminal-lazy-persistence.test.ts: the first persistent monitor creates the lease and the
/// manifest together.
#[tokio::test]
async fn the_first_persistent_monitor_creates_the_lease_and_the_manifest_together() {
    let id = "terminal-lazy-first";
    let encoded = maho_core::session_sidecar_store::encoded_session_id(id);
    let dir = tempfile::tempdir().unwrap();
    let ctx = context_for(dir.path(), id);
    let api = api(dir.path());
    start(&api, &ctx, SessionReason::Startup).await;
    assert!(!state_dir(dir.path()).exists());
    let result = (monitor_tool(&api).execute)(maho_tools::definition::ToolCall {
        id: "first",
        params: serde_json::json!({"description":"first watch","command":"cat","persistent":true}),
        signal: Default::default(),
        on_update: None,
        context: None,
    })
    .await
    .expect("persistent monitor starts");
    assert!(result.details.is_some());
    let mut files = std::fs::read_dir(state_dir(dir.path()))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| !name.starts_with('.'))
        .collect::<Vec<_>>();
    files.sort();
    let mut expected = vec![
        format!("{encoded}.json"),
        format!("{encoded}.lease"),
        "state".to_owned(),
    ];
    expected.sort();
    assert_eq!(files, expected);
    let saved: serde_json::Value = serde_json::from_slice(
        &std::fs::read(state_dir(dir.path()).join(format!("{encoded}.json"))).unwrap(),
    )
    .unwrap();
    assert_eq!(saved["monitors"][0]["description"], "first watch");
    shutdown(&api, &ctx, SessionReason::Quit).await;
}

#[tokio::test]
async fn session_start_acquires_the_lease_and_shutdown_records_then_releases_it() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let lease = state_dir(dir.path()).join(format!("{}.lease", encoded()));
    let manifest = state_dir(dir.path()).join(format!("{}.json", encoded()));
    seed_manifest(dir.path(), "terminal-lifecycle");
    let api = api(dir.path());
    start(&api, &ctx, SessionReason::Startup).await;
    assert!(
        lease.is_file(),
        "the lease must be acquired from the session dir"
    );
    shutdown(&api, &ctx, SessionReason::Quit).await;
    assert!(!lease.exists(), "shutdown releases the lease");
    assert!(manifest.is_file(), "shutdown records the manifest");
}

#[tokio::test]
async fn a_reload_generation_inherits_the_lease_and_records_and_releases_on_quit() {
    // Its own session id: the lease token map is process-wide and keyed by session.
    let id = "terminal-lifecycle-reload";
    let encoded = maho_core::session_sidecar_store::encoded_session_id(id);
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = context(dir.path());
    ctx.session_manager = Arc::new(Session {
        dir: dir.path().into(),
        id,
    });
    let lease = state_dir(dir.path()).join(format!("{encoded}.lease"));
    let manifest = state_dir(dir.path()).join(format!("{encoded}.json"));
    let owner = api(dir.path());
    start(&owner, &ctx, SessionReason::Startup).await;
    // A pre-reload persistent watch: recorded at once, so the manifest exists before the reload.
    let monitor = owner
        .registered
        .tools
        .iter()
        .find(|tool| tool.definition.name == "monitor")
        .expect("monitor tool");
    let result = (monitor.definition.execute)(maho_tools::definition::ToolCall {
        id: "pre-reload",
        params: serde_json::json!({"description":"pre-reload watch","command":"cat","persistent":true}),
        signal: Default::default(),
        on_update: None,
        context: None,
    })
    .await
    .expect("persistent monitor starts");
    let monitor_id = result
        .details
        .as_ref()
        .and_then(|details| details["monitor_id"].as_str())
        .expect("monitor id")
        .to_owned();
    assert!(manifest.is_file(), "the registration is recorded at once");
    assert!(lease.is_file(), "the first durable monitor took the lease");
    shutdown(&owner, &ctx, SessionReason::Reload).await;
    assert!(lease.is_file(), "a reload keeps the lease");
    let reloaded = api(dir.path());
    start(&reloaded, &ctx, SessionReason::Reload).await;
    assert!(lease.is_file());
    shutdown(&reloaded, &ctx, SessionReason::Quit).await;
    assert!(
        !lease.exists(),
        "the inherited lease is released by (path, own pid)"
    );
    assert!(
        manifest.is_file(),
        "the reload generation records the manifest"
    );
    // SF-2 seedFromDisk: the reload writer started from the pre-reload manifest, so the watch
    // that survived the reload is still recorded (suspended) after quit.
    let saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&manifest).expect("manifest written"))
            .expect("manifest json");
    let monitors = saved["monitors"].as_array().expect("monitors");
    assert_eq!(
        monitors.len(),
        1,
        "the pre-reload watch survives the reload: {saved}"
    );
    assert_eq!(monitors[0]["monitorId"], monitor_id);
    assert_eq!(monitors[0]["suspended"], true);
}

#[tokio::test]
async fn a_context_without_a_session_dir_keeps_no_durable_terminal_state() {
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = context(dir.path());
    ctx.session_manager = Arc::new(Session {
        dir: PathBuf::new(),
        id: "terminal-lifecycle",
    });
    let api = api(dir.path());
    start(&api, &ctx, SessionReason::Startup).await;
    shutdown(&api, &ctx, SessionReason::Quit).await;
    assert!(
        !state_dir(dir.path()).exists(),
        "no session dir means no lease and no manifest"
    );
}

#[tokio::test]
async fn a_persistent_monitor_created_through_the_registered_tool_is_recorded_in_the_manifest() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let manifest = state_dir(dir.path()).join(format!("{}.json", encoded()));
    let api = api(dir.path());
    start(&api, &ctx, SessionReason::Startup).await;
    let monitor = api
        .registered
        .tools
        .iter()
        .find(|tool| tool.definition.name == "monitor")
        .expect("monitor tool");
    let result = (monitor.definition.execute)(maho_tools::definition::ToolCall {
        id: "durable",
        params: serde_json::json!({"description":"stdin watch","command":"cat","persistent":true}),
        signal: Default::default(),
        on_update: None,
        context: None,
    })
    .await
    .expect("persistent monitor starts");
    let monitor_id = result
        .details
        .as_ref()
        .and_then(|details| details["monitor_id"].as_str())
        .expect("monitor id")
        .to_owned();
    shutdown(&api, &ctx, SessionReason::Quit).await;
    let saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&manifest).expect("manifest written"))
            .expect("manifest json");
    let monitors = saved["monitors"].as_array().expect("monitors");
    assert_eq!(
        monitors.len(),
        1,
        "the tool-created durable monitor is recorded: {saved}"
    );
    assert_eq!(monitors[0]["monitorId"], monitor_id);
    assert_eq!(monitors[0]["suspended"], true);
}

/// A spec the monitor tool queued while no writer was bound (upstream `handMonitorSpec`) is
/// drained into the writer SessionStart binds, on the fresh-start (`own`) and the reload path,
/// and is in the manifest the next shutdown writes. The binding map is process-wide, so each
/// case uses its own session id.
async fn queued_spec_is_recorded_after_session_start(
    id: &'static str,
    reason: SessionReason,
    dir: tempfile::TempDir,
) {
    use maho_ext_terminal::terminal_manifest_model::{MonitorRegistration, MonitorSpec};
    let mut ctx = context(dir.path());
    ctx.session_manager = Arc::new(Session {
        dir: dir.path().into(),
        id,
    });
    let manifest = state_dir(dir.path()).join(format!(
        "{}.json",
        maho_core::session_sidecar_store::encoded_session_id(id)
    ));
    seed_manifest(dir.path(), id);
    assert!(
        maho_ext_terminal::tools::monitor_manifest_binding::hand_monitor_spec(
            Some(id),
            MonitorRegistration {
                monitor_id: "mon_QUEUEDWHILEUNBND".into(),
                spec: MonitorSpec::Command {
                    description: "queued watch".into(),
                    command: "cat".into(),
                    filter: None,
                    human_input: None,
                    wakes_per_hour: None,
                    cwd: None,
                    persistent: true,
                },
            },
        )
        .is_none(),
        "no writer is bound yet, so the spec is queued"
    );
    let (api, first_sync) = api_with_first_sync(dir.path());
    start_settling(&api, &first_sync, &ctx, reason).await;
    assert!(
        maho_ext_terminal::tools::monitor_manifest_binding::is_terminal_manifest_writer_bound(id)
    );
    assert_eq!(
        maho_ext_terminal::tools::monitor_manifest_binding::pending_durable_spec_count(id),
        0,
        "the queue drained into the bound writer"
    );
    // The drain records through the bound writer, which persists at once: the entry is on disk
    // before any shutdown (the spec has no live runtime here, so the shutdown sync would drop it).
    let saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&manifest).expect("manifest written"))
            .expect("manifest json");
    let monitors = saved["monitors"].as_array().expect("monitors");
    assert_eq!(monitors.len(), 1, "the queued spec is recorded: {saved}");
    assert_eq!(monitors[0]["monitorId"], "mon_QUEUEDWHILEUNBND");
    shutdown(&api, &ctx, SessionReason::Quit).await;
}

#[tokio::test]
async fn a_spec_queued_while_unbound_is_recorded_after_a_fresh_session_start() {
    queued_spec_is_recorded_after_session_start(
        "terminal-queued-fresh",
        SessionReason::Startup,
        tempfile::tempdir().unwrap(),
    )
    .await;
}

/// The reload bind path: the pre-reload generation holds the lease and detaches on its reload
/// shutdown (upstream `detachPersistence` unbinds), a spec is queued while unbound, and the reload
/// generation that inherits the lease drains it.
#[tokio::test]
async fn a_spec_queued_while_unbound_is_recorded_after_a_reload_session_start() {
    let id = "terminal-queued-reload";
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = context(dir.path());
    ctx.session_manager = Arc::new(Session {
        dir: dir.path().into(),
        id,
    });
    seed_manifest(dir.path(), id);
    let owner = api(dir.path());
    start(&owner, &ctx, SessionReason::Startup).await;
    assert!(
        maho_ext_terminal::tools::monitor_manifest_binding::is_terminal_manifest_writer_bound(id)
    );
    shutdown(&owner, &ctx, SessionReason::Reload).await;
    assert!(
        !maho_ext_terminal::tools::monitor_manifest_binding::is_terminal_manifest_writer_bound(id),
        "a reload shutdown detaches the recorder"
    );
    queued_spec_is_recorded_after_session_start(id, SessionReason::Reload, dir).await;
}

/// terminal-restore-session.test.ts (g): a print-mode (one-shot) start restores nothing and takes
/// no lease; json likewise (upstream `terminalStateDir` skips both).
#[tokio::test]
async fn a_print_or_json_start_takes_no_lease_and_records_no_manifest() {
    for mode in [ExtensionMode::Print, ExtensionMode::Json] {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = context(dir.path());
        ctx.mode = mode;
        let api = api(dir.path());
        start(&api, &ctx, SessionReason::Startup).await;
        assert!(
            !state_dir(dir.path()).exists(),
            "{mode:?}: no lease is taken"
        );
        shutdown(&api, &ctx, SessionReason::Quit).await;
        assert!(
            !state_dir(dir.path()).exists(),
            "{mode:?}: no manifest is recorded"
        );
    }
}

/// The token the lease file records for `id`.
fn lease_token(dir: &Path, id: &str) -> Option<String> {
    let encoded = maho_core::session_sidecar_store::encoded_session_id(id);
    let raw = std::fs::read(state_dir(dir).join(format!("{encoded}.lease"))).ok()?;
    maho_ext_terminal::manifest_lease::read_lease_record(&raw)?.token
}

/// A context for session `id` whose session dir is `dir`.
fn context_for(dir: &Path, id: &'static str) -> ExtensionContext {
    let mut ctx = context(dir);
    ctx.session_manager = Arc::new(Session {
        dir: dir.into(),
        id,
    });
    ctx
}

/// The resumed generation owns the lease under a new token: it acquired (or re-entered) and did
/// not wait on a "held by" holder, which would leave the lease file on the first token.
fn assert_owned_under_a_new_token(dir: &Path, id: &str, first: &str) {
    let encoded = maho_core::session_sidecar_store::encoded_session_id(id);
    let current = maho_ext_terminal::manifest_lease::current_lease_token(&encoded)
        .expect("the resumed generation holds a token");
    assert_ne!(current, first, "the token rotates");
    assert_eq!(lease_token(dir, id).as_deref(), Some(current.as_str()));
}

/// terminal-restore-session.test.ts (h): an in-process /resume rotates the token and owns the
/// lease, never "held by".
#[tokio::test]
async fn an_in_process_resume_rotates_the_token_and_is_never_held_by() {
    let id = "terminal-lifecycle-resume";
    let dir = tempfile::tempdir().unwrap();
    let ctx = context_for(dir.path(), id);
    seed_manifest(dir.path(), id);
    let api = api(dir.path());
    start(&api, &ctx, SessionReason::Startup).await;
    let first = lease_token(dir.path(), id).expect("the fresh start holds a v2 lease");
    shutdown(&api, &ctx, SessionReason::Resume).await;
    start(&api, &ctx, SessionReason::Resume).await;
    assert_owned_under_a_new_token(dir.path(), id, &first);
    shutdown(&api, &ctx, SessionReason::Quit).await;
    assert_eq!(lease_token(dir.path(), id), None, "quit releases the lease");
}

/// terminal-restore-session.test.ts (h2): a lease this process never released (its shutdown cut
/// short, so the stale same-pid record is back on disk) is re-entered, not "held by".
#[tokio::test]
async fn a_same_pid_lease_left_by_a_cut_short_shutdown_is_re_entered() {
    let id = "terminal-lifecycle-reentry";
    let dir = tempfile::tempdir().unwrap();
    let ctx = context_for(dir.path(), id);
    let lease = state_dir(dir.path()).join(format!(
        "{}.lease",
        maho_core::session_sidecar_store::encoded_session_id(id)
    ));
    seed_manifest(dir.path(), id);
    let api = api(dir.path());
    start(&api, &ctx, SessionReason::Startup).await;
    let stale = std::fs::read(&lease).unwrap();
    let first = lease_token(dir.path(), id).expect("the fresh start holds a v2 lease");
    shutdown(&api, &ctx, SessionReason::Resume).await;
    assert!(!lease.exists(), "the resume shutdown released the lease");
    std::fs::write(&lease, stale).unwrap();
    start(&api, &ctx, SessionReason::Resume).await;
    assert_owned_under_a_new_token(dir.path(), id, &first);
    shutdown(&api, &ctx, SessionReason::Quit).await;
    assert!(!lease.exists(), "quit releases the re-entered lease");
}

#[tokio::test]
async fn shutdown_publishes_an_empty_monitor_wake_source_after_a_live_monitor() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let api = api(dir.path());
    let (sender, mut states) = tokio::sync::mpsc::unbounded_channel();
    let _subscription = api.events.on(
        "wake_source_state",
        Arc::new(move |state| {
            if state["source"] == "terminal-monitors" {
                sender
                    .send(state["activeCount"].clone())
                    .expect("monitor state");
            }
        }),
    );
    start(&api, &ctx, SessionReason::Startup).await;
    let monitor = api
        .registered
        .tools
        .iter()
        .find(|tool| tool.definition.name == "monitor")
        .expect("monitor tool");
    (monitor.definition.execute)(maho_tools::definition::ToolCall {
        id: "live",
        params: serde_json::json!({"description":"stdin watch","command":"cat"}),
        signal: Default::default(),
        on_update: None,
        context: None,
    })
    .await
    .expect("monitor starts");
    let live = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if states.recv().await.expect("state stream") == 1 {
                return;
            }
        }
    })
    .await;
    assert!(
        live.is_ok(),
        "the live monitor is published as one wake source"
    );
    shutdown(&api, &ctx, SessionReason::Quit).await;
    let mut last = None;
    while let Ok(count) = states.try_recv() {
        last = Some(count);
    }
    assert_eq!(
        last,
        Some(serde_json::json!(0)),
        "shutdown leaves no stale monitor wake count"
    );
}

/// The wakes one generation of the extension hands to its session, each answered with this receipt.
struct Wakes(
    tokio::sync::mpsc::UnboundedSender<CustomMessage>,
    MessageDeliveryReceipt,
);
impl ExtensionActions for Wakes {
    fn send_message(
        &self,
        message: CustomMessage,
        _: SendMessageOptions,
    ) -> Result<(), ExtensionFailure> {
        self.0
            .send(message)
            .map_err(|error| ExtensionFailure::new(error.to_string()))
    }
    fn send_message_with_receipt(
        &self,
        message: CustomMessage,
        options: SendMessageOptions,
    ) -> Result<MessageDeliveryReceipt, ExtensionFailure> {
        self.send_message(message, options)?;
        Ok(self.1.clone())
    }
    fn send_user_message(
        &self,
        _: UserMessageContent,
        _: SendUserMessageOptions,
    ) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn append_entry(&self, _: &str, _: Option<JsonValue>) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn get_all_tools(&self) -> Result<Vec<ToolInfo>, ExtensionFailure> {
        Ok(vec![])
    }
}

/// The text of one wake.
fn wake_text(wake: &CustomMessage) -> &str {
    let ToolContent::Text { text, .. } = &wake.content[0] else {
        panic!("expected a text wake: {wake:?}");
    };
    text
}

/// [`context_for`] with a model bound: without one no wake is sent.
fn context_with_model(dir: &Path, id: &'static str) -> ExtensionContext {
    let mut ctx = context_for(dir, id);
    ctx.model = Some(
        maho_ai::models_generated::get_builtin_model("google", "gemini-2.5-flash")
            .expect("catalog model")
            .clone(),
    );
    ctx
}

/// LOSS regression: the lines a monitor notifier still had queued when the session reloaded are
/// sent by the next generation's notifier, once.
#[tokio::test]
async fn monitor_lines_queued_at_a_reload_are_sent_by_the_next_generation() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context_with_model(dir.path(), "terminal-reload-queued-lines");
    let set_coalesce_window = |ms: u32| {
        std::fs::write(
            dir.path().join("settings.json"),
            serde_json::json!({"terminal":{"monitorCoalesceWindowMs":ms}}).to_string(),
        )
        .expect("write settings");
    };
    // The old notifier holds the lines far longer than the reload takes to come.
    set_coalesce_window(60_000);
    let old = api(dir.path());
    let (sender, mut old_wakes) = tokio::sync::mpsc::unbounded_channel();
    old.runtime
        .bind(Arc::new(Wakes(sender, MessageDeliveryReceipt::delivered())));
    let (ended_sender, mut ended) = tokio::sync::mpsc::unbounded_channel();
    let _subscription = old.events.on(
        maho_ext_terminal::shared::TERMINAL_MONITOR_ENDED_EVENT,
        Arc::new(move |_| ended_sender.send(()).expect("ended listener")),
    );
    start(&old, &ctx, SessionReason::Startup).await;
    (monitor_tool(&old).execute)(maho_tools::definition::ToolCall {
        id: "queued",
        params: serde_json::json!({"description":"one line","command":"echo before-the-reload"}),
        signal: Default::default(),
        on_update: None,
        context: None,
    })
    .await
    .expect("monitor starts");
    // The ended event comes after the watch's lines and its summary reached the notifier.
    tokio::time::timeout(std::time::Duration::from_secs(10), ended.recv())
        .await
        .expect("the watch ends in time")
        .expect("ended event");
    shutdown(&old, &ctx, SessionReason::Reload).await;
    assert!(
        old_wakes.try_recv().is_err(),
        "the lines were still queued at the reload"
    );

    set_coalesce_window(1);
    let reloaded = api(dir.path());
    let (sender, mut wakes) = tokio::sync::mpsc::unbounded_channel();
    reloaded
        .runtime
        .bind(Arc::new(Wakes(sender, MessageDeliveryReceipt::delivered())));
    start(&reloaded, &ctx, SessionReason::Reload).await;
    let wake = tokio::time::timeout(std::time::Duration::from_secs(10), wakes.recv())
        .await
        .expect("the queued lines are sent after the reload")
        .expect("wake");
    let text = wake_text(&wake);
    assert!(text.contains("before-the-reload"), "{text}");
    assert!(text.contains("watcher completed"), "{text}");
    shutdown(&reloaded, &ctx, SessionReason::Quit).await;
    assert!(wakes.try_recv().is_err(), "the lines are sent once");
}

/// LOSS regression: a process that dies runs no shutdown handler. The lines its notifier had queued are
/// sent by the next start of the session, once.
#[tokio::test]
async fn monitor_lines_queued_at_a_crash_are_sent_by_the_next_start() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context_with_model(dir.path(), "terminal-crash-queued-lines");
    let set_coalesce_window = |ms: u32| {
        std::fs::write(
            dir.path().join("settings.json"),
            serde_json::json!({"terminal":{"monitorCoalesceWindowMs":ms}}).to_string(),
        )
        .expect("write settings");
    };
    set_coalesce_window(60_000);
    let crashed = api(dir.path());
    let (sender, mut crashed_wakes) = tokio::sync::mpsc::unbounded_channel();
    crashed
        .runtime
        .bind(Arc::new(Wakes(sender, MessageDeliveryReceipt::delivered())));
    let (ended_sender, mut ended) = tokio::sync::mpsc::unbounded_channel();
    let _subscription = crashed.events.on(
        maho_ext_terminal::shared::TERMINAL_MONITOR_ENDED_EVENT,
        Arc::new(move |_| ended_sender.send(()).expect("ended listener")),
    );
    start(&crashed, &ctx, SessionReason::Startup).await;
    (monitor_tool(&crashed).execute)(maho_tools::definition::ToolCall {
        id: "queued",
        params: serde_json::json!({"description":"one line","command":"echo before-the-crash"}),
        signal: Default::default(),
        on_update: None,
        context: None,
    })
    .await
    .expect("monitor starts");
    let limit = std::time::Duration::from_secs(10);
    tokio::time::timeout(limit, ended.recv())
        .await
        .expect("the watch ends in time")
        .expect("ended event");
    // The notifier's task writes the file before it waits again; this runtime has one thread.
    tokio::task::yield_now().await;
    assert!(crashed_wakes.try_recv().is_err(), "nothing was sent yet");

    set_coalesce_window(1);
    let restarted = api(dir.path());
    let (sender, mut wakes) = tokio::sync::mpsc::unbounded_channel();
    restarted
        .runtime
        .bind(Arc::new(Wakes(sender, MessageDeliveryReceipt::delivered())));
    start(&restarted, &ctx, SessionReason::Startup).await;
    // The dead process's lease is this process's own here, so a notice about it comes as well.
    let wake = tokio::time::timeout(limit, async {
        loop {
            let wake = wakes.recv().await.expect("wake");
            if wake.custom_type
                == maho_ext_terminal::monitor_notify::MONITOR_NOTIFICATION_CUSTOM_TYPE
            {
                break wake;
            }
        }
    })
    .await
    .expect("the kept lines are sent");
    let text = wake_text(&wake);
    assert_eq!(text.matches("before-the-crash").count(), 1, "{text}");
    assert!(text.contains("watcher completed"), "{text}");
    shutdown(&restarted, &ctx, SessionReason::Quit).await;
    assert!(wakes.try_recv().is_err(), "the lines are sent once");
    drop(crashed);
}

/// Runs the registered tool `name` of `api` and returns the details of its result.
#[cfg(unix)]
async fn call_tool(api: &ExtensionApi, name: &str, params: serde_json::Value) -> serde_json::Value {
    let tool = api
        .registered
        .tools
        .iter()
        .find(|tool| tool.definition.name == name)
        .expect("registered tool");
    (tool.definition.execute)(maho_tools::definition::ToolCall {
        id: name,
        params,
        signal: Default::default(),
        on_update: None,
        context: None,
    })
    .await
    .expect("the tool call succeeds")
    .details
    .unwrap_or_default()
}

/// LOSS regression: what a monitor notifier still had queued when the session ended is sent by the
/// shutdown handler, once: inline lines, the lines beyond a wake's cap (their file is written only
/// while the watch is registered) and the summary of a watch that ended. The wake the session already
/// holds is not sent again, and the watch the quit kills adds nothing: the next start reports it.
/// The commands need a Unix terminal: `stty`, and lines longer than a Windows console is wide.
#[cfg(unix)]
#[tokio::test]
async fn monitor_lines_queued_at_a_quit_are_sent_once_before_the_watches_are_killed() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context_with_model(dir.path(), "terminal-quit-queued-lines");
    std::fs::write(
        dir.path().join("settings.json"),
        serde_json::json!({"terminal":{
            "monitorCoalesceWindowMs":1,
            "monitorMaxLinesPerInjection":1,
            "monitorMaxCharsPerInjection":1024,
        }})
        .to_string(),
    )
    .expect("write settings");
    let api = api(dir.path());
    let (sender, mut wakes) = tokio::sync::mpsc::unbounded_channel();
    // No receipt ever settles, like behind a long turn: the first wake holds back every later line.
    api.runtime
        .bind(Arc::new(Wakes(sender, MessageDeliveryReceipt::pending())));
    let (fired_sender, mut fired) = tokio::sync::mpsc::unbounded_channel();
    let _fires = api.events.on(
        maho_ext_terminal::shared::TERMINAL_MONITOR_STATE_EVENT,
        Arc::new(move |state| {
            fired_sender
                .send(state["monitors"][0]["fireCount"].clone())
                .expect("state listener");
        }),
    );
    let (ended_sender, mut ended) = tokio::sync::mpsc::unbounded_channel();
    let _ends = api.events.on(
        maho_ext_terminal::shared::TERMINAL_MONITOR_ENDED_EVENT,
        Arc::new(move |_| ended_sender.send(()).expect("ended listener")),
    );
    let limit = std::time::Duration::from_secs(10);
    start(&api, &ctx, SessionReason::Startup).await;

    let live = call_tool(
        &api,
        "monitor",
        serde_json::json!({
            "description":"live",
            "command":"stty -echo; echo line-one; read go; printf 'line-two-%0450d\\nline-three\\nline-four\\n' 0; cat",
            "persistent":true,
        }),
    )
    .await;
    let first = tokio::time::timeout(limit, wakes.recv())
        .await
        .expect("the first line wakes the session")
        .expect("wake");
    assert!(wake_text(&first).contains("line-one"));
    call_tool(
        &api,
        "bash_input",
        serde_json::json!({"bash_id":live["bash_id"],"input":"go"}),
    )
    .await;
    // A watch counts a line and hands it to the notifier in one step, and this runtime has one
    // thread: once the fourth line is counted, all four have reached the notifier.
    tokio::time::timeout(limit, async {
        while fired.recv().await.expect("state stream") != 4 {}
    })
    .await
    .expect("the live watch prints in time");
    let done = call_tool(
        &api,
        "monitor",
        serde_json::json!({"description":"done","command":"printf 'line-five-%0450d\\n' 0"}),
    )
    .await;
    // The ended event comes after the watch's lines and its summary reached the notifier.
    tokio::time::timeout(limit, ended.recv())
        .await
        .expect("the watch ends in time")
        .expect("ended event");
    assert!(wakes.try_recv().is_err(), "the rest is still queued");

    shutdown(&api, &ctx, SessionReason::Quit).await;
    let sent = std::iter::from_fn(|| wakes.try_recv().ok()).collect::<Vec<_>>();
    let text = sent.iter().map(wake_text).collect::<Vec<_>>().join("\n");
    assert_eq!(
        sent.len(),
        2,
        "the long lines do not fit in one wake: {text}"
    );
    for (line, times) in [("line-one", 0), ("line-two", 1), ("line-five", 1)] {
        assert_eq!(text.matches(line).count(), times, "{line}: {text}");
    }
    let overflow = maho_ext_terminal::monitor_overflow_file::monitor_overflow_path(
        &state_dir(dir.path()),
        live["monitor_id"].as_str().expect("monitor id"),
    );
    assert_eq!(
        std::fs::read_to_string(overflow).expect("overflow file"),
        "line-three\nline-four\n"
    );
    let kinds_of = |watch: &serde_json::Value| {
        sent.iter()
            .filter_map(|wake| wake.details.as_ref()?["monitors"].as_array())
            .flatten()
            .filter(|monitor| monitor["id"] == watch["bash_id"])
            .map(|monitor| monitor["kinds"].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(kinds_of(&live), [serde_json::json!(["line"])]);
    assert_eq!(kinds_of(&done), [serde_json::json!(["line", "summary"])]);
}
