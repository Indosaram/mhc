use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::support;
use maho_ext_api::*;
use maho_ext_mcp::config::{hash_config, normalize_server};
use maho_ext_mcp::config_schema::ServerConfigWire;
use maho_ext_mcp::host_registry::HostMcpRegistry;
use serde_json::json;

struct TestSession;
impl ToolSessionManager for TestSession {
    fn session_id(&self) -> &str {
        "session"
    }
    fn session_file(&self) -> Option<&Path> {
        None
    }
}
impl SessionManager for TestSession {
    fn get_entries(&self) -> Vec<SessionEntry> {
        Vec::new()
    }
    fn get_branch(&self) -> Vec<SessionEntry> {
        Vec::new()
    }
    fn get_leaf_id(&self) -> Option<String> {
        None
    }
    fn get_session_name(&self) -> Option<String> {
        None
    }
}
struct TestRegistry;
impl ModelRegistry for TestRegistry {
    fn get_all(&self) -> Vec<Model> {
        Vec::new()
    }
    fn get_available(&self) -> Vec<Model> {
        Vec::new()
    }
    fn find(&self, _: &str, _: &str) -> Option<Model> {
        None
    }
    fn has_configured_auth(&self, _: &Model) -> bool {
        false
    }
    fn get_api_key_for_provider<'a>(&'a self, _: &'a str) -> ExtensionFuture<'a, Option<String>> {
        Box::pin(async { Ok(Some("faux".into())) })
    }
}
struct TestUi;
impl ExtensionUi for TestUi {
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
        Box::pin(async { Err("UI not available".into()) })
    }
    fn theme(&self) -> Theme {
        Theme::default()
    }
}
fn context() -> ExtensionContext {
    ExtensionContext {
        ui: Arc::new(TestUi),
        mode: ExtensionMode::Print,
        has_ui: false,
        cwd: "/tmp".into(),
        agent_dir: "/tmp/agent".into(),
        session_manager: Arc::new(TestSession),
        model_registry: Arc::new(TestRegistry),
        model: None,
        thinking_level: None,
        service_tier: None,
        effective_service_tier: None,
        scoped_models: Vec::new(),
        goal_store_file: None,
        loaded_extension_paths: Vec::new(),
        signal: None,
        steering_signal: None,
        is_idle_fn: Arc::new(|| true),
        wait_for_idle_fn: Arc::new(|| Box::pin(async {})),
        is_project_trusted_fn: Arc::new(|| true),
        is_compacting_fn: Arc::new(|| false),
        get_system_prompt_fn: Arc::new(|| "base".into()),
        get_system_prompt_options_fn: Arc::new(|| BuildSystemPromptOptions {
            cwd: "/tmp".into(),
            ..Default::default()
        }),
        registered_mcp_servers: Vec::new(),
        update_tool_hook_status: None,
        idle_coordinator: None,
        logger: None,
        defer_macrotask: None,
        compaction_signal: Default::default(),
    }
}

struct McpExtension {
    registry: Arc<HostMcpRegistry>,
}
impl Extension for McpExtension {
    fn register(&self, api: &mut ExtensionApi) {
        maho_ext_mcp::index::register_mcp_lifecycle(api, self.registry.clone(), 1);
    }
}

/// The MCP service log, where the lifecycle reports its async errors (upstream `wrapAsync` sink).
fn service_log(agent_dir: &Path) -> String {
    std::fs::read_to_string(agent_dir.join("service.log")).unwrap_or_default()
}

fn seed_direct_server(agent_dir: &Path) {
    let declaration = json!({"type":"stdio","command":support::node(),"args":[support::senpi("packages/coding-agent/test/mcp/fixtures/stdio-server.ts"),"--tools","2"],"exposure":"direct"});
    std::fs::write(
        agent_dir.join("mcp.json"),
        json!({"mcpServers":{"fx":declaration.clone()}}).to_string(),
    )
    .expect("write mcp.json");
    let config: ServerConfigWire =
        serde_json::from_value(declaration).expect("parse the mcp server declaration");
    let hash = hash_config(&normalize_server(config), Some(agent_dir))
        .expect("hash the seeded server config");
    let cache_dir = agent_dir.join("cache");
    std::fs::create_dir_all(&cache_dir).expect("create the cache dir");
    let catalog = json!({"version":1,"servers":{"fx":{"configHash":hash,"fetchedAt":jiff::Timestamp::now().as_millisecond() as f64,
        "tools":[{"name":"alpha","inputSchema":{"type":"object","properties":{"q":{"type":"string"}}}}],"resources":[],"prompts":[]}}});
    std::fs::write(cache_dir.join("mcp-cache.json"), catalog.to_string())
        .expect("write mcp-cache.json");
}

#[tokio::test]
async fn first_use_attach_failure_is_logged_and_not_retried() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("mcp.json"), "{ invalid").unwrap();
    let mut ctx = context();
    ctx.cwd = root.path().into();
    ctx.agent_dir = root.path().into();
    let registered = LoadedExtension::new("builtin:mcp", root.path().into(), SourceInfo::default());
    let mut api = ExtensionApi::new(
        registered,
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    let service = maho_ext_mcp::index::register_mcp_lifecycle(
        &mut api,
        Arc::new(HostMcpRegistry::default()),
        1,
    );
    let mut call = ExtensionEvent::ToolCall(ToolCallEvent {
        tool_call_id: "call".into(),
        tool_name: "bash".into(),
        input: json!({}),
        parent_tool_call_id: None,
    });
    (api.registered.handlers[&EventKind::ToolCall][0])(&mut call, &ctx)
        .await
        .expect("tool call starts the attach");
    let mut before = ExtensionEvent::BeforeAgentStart(BeforeAgentStartEvent {
        prompt: "hello".into(),
        trigger: "prompt".into(),
        preview: false,
        images: None,
        system_prompt: "base".into(),
        system_prompt_options: BuildSystemPromptOptions::default(),
    });
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        (api.registered.handlers[&EventKind::BeforeAgentStart][0])(&mut before, &ctx),
    )
    .await
    .expect("attach settles");
    // index.ts `onBeforeAgentStart` reports the error to the MCP log and the turn goes on.
    assert!(matches!(result, Ok(EventResult::None)), "the turn goes on");
    let log = service_log(root.path());
    assert!(log.contains("mcp.before_agent_start"), "{log}");
    assert!(log.contains("Invalid MCP config"), "{log}");

    // The context attached once; neither a later tool call nor a later turn attaches again.
    std::fs::write(root.path().join("mcp.json"), "{}").unwrap();
    (api.registered.handlers[&EventKind::ToolCall][0])(&mut call, &ctx)
        .await
        .expect("tool call");
    let result =
        (api.registered.handlers[&EventKind::BeforeAgentStart][0])(&mut before, &ctx).await;
    assert!(matches!(result, Ok(EventResult::None)), "the turn goes on");
    assert!(service.lock().await.config.is_none(), "no second attach");
    assert_eq!(
        service_log(root.path())
            .matches("Invalid MCP config")
            .count(),
        2,
        "the later turn reports the same failure"
    );
}

// upstream `onBeforeAgentStart` awaits a first-use attach without a bound. The port bounds the
// turn's wait; a bound that runs out fails that turn only, and the attach still completes for the
// next one.
#[tokio::test(start_paused = true)]
async fn a_first_use_attach_slower_than_the_turn_bound_still_attaches() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("mcp.json"), "{}").unwrap();
    let mut ctx = context();
    ctx.cwd = root.path().into();
    ctx.agent_dir = root.path().into();
    let registered = LoadedExtension::new("builtin:mcp", root.path().into(), SourceInfo::default());
    let mut api = ExtensionApi::new(
        registered,
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    let service = maho_ext_mcp::index::register_mcp_lifecycle(
        &mut api,
        Arc::new(HostMcpRegistry::default()),
        1,
    );
    let guard = service.lock().await;
    let mut call = ExtensionEvent::ToolCall(ToolCallEvent {
        tool_call_id: "call".into(),
        tool_name: "bash".into(),
        input: json!({}),
        parent_tool_call_id: None,
    });
    (api.registered.handlers[&EventKind::ToolCall][0])(&mut call, &ctx)
        .await
        .expect("tool call starts the attach");
    let before = &api.registered.handlers[&EventKind::BeforeAgentStart][0];
    // The held service lock keeps the attach waiting past the bound (virtual time).
    let result = before(&mut turn_event(), &ctx).await;
    assert!(matches!(result, Ok(EventResult::None)), "the turn goes on");
    assert!(service_log(root.path()).contains("MCP attach timed out"));
    drop(guard);
    let result = before(&mut turn_event(), &ctx).await;
    assert!(
        matches!(result, Ok(EventResult::BeforeAgentStart(_))),
        "the later turn composes the MCP block: {}",
        service_log(root.path())
    );
    assert!(!service_log(root.path()).contains("without a result"));
    assert!(
        service.lock().await.config.is_some(),
        "the attach completed"
    );
}

// upstream's lazy attach in `onBeforeAgentStart` is a promise that keeps running when the turn is
// abandoned. A turn whose preparation is dropped mid-attach (Esc) must not leave MCP off for the
// session: the next turn gets the attach's outcome.
#[tokio::test]
async fn a_turn_dropped_during_its_lazy_attach_leaves_the_attach_running() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("mcp.json"), "{}").unwrap();
    let mut ctx = context();
    ctx.cwd = root.path().into();
    ctx.agent_dir = root.path().into();
    let registered = LoadedExtension::new("builtin:mcp", root.path().into(), SourceInfo::default());
    let mut api = ExtensionApi::new(
        registered,
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    let service = maho_ext_mcp::index::register_mcp_lifecycle(
        &mut api,
        Arc::new(HostMcpRegistry::default()),
        1,
    );
    let before = &api.registered.handlers[&EventKind::BeforeAgentStart][0];
    // The held service lock keeps the lazy attach pending while the first turn is dropped.
    let guard = service.lock().await;
    {
        let mut event = turn_event();
        let turn = before(&mut event, &ctx);
        tokio::pin!(turn);
        assert!(futures::poll!(&mut turn).is_pending());
    }
    drop(guard);
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        before(&mut turn_event(), &ctx),
    )
    .await
    .expect("the attach settles");
    assert!(
        matches!(result, Ok(EventResult::BeforeAgentStart(_))),
        "the later turn composes the MCP block: {}",
        service_log(root.path())
    );
    assert!(
        service.lock().await.config.is_some(),
        "the attach completed"
    );
}

#[tokio::test]
async fn shutdown_cancels_a_first_use_attach_waiting_for_the_service() {
    let root = tempfile::tempdir().unwrap();
    let mut ctx = context();
    ctx.cwd = root.path().into();
    ctx.agent_dir = root.path().into();
    let registered = LoadedExtension::new("builtin:mcp", root.path().into(), SourceInfo::default());
    let mut api = ExtensionApi::new(
        registered,
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    let service = maho_ext_mcp::index::register_mcp_lifecycle(
        &mut api,
        Arc::new(HostMcpRegistry::default()),
        1,
    );
    let guard = service.lock().await;
    let mut call = ExtensionEvent::ToolCall(ToolCallEvent {
        tool_call_id: "call".into(),
        tool_name: "bash".into(),
        input: json!({}),
        parent_tool_call_id: None,
    });
    (api.registered.handlers[&EventKind::ToolCall][0])(&mut call, &ctx)
        .await
        .expect("tool call starts the attach");
    let mut shutdown = ExtensionEvent::SessionShutdown(SessionShutdownEvent {
        reason: SessionReason::Quit,
        target_session_file: None,
        signal: None,
    });
    let shutdown = (api.registered.handlers[&EventKind::SessionShutdown][0])(&mut shutdown, &ctx);
    drop(guard);
    tokio::time::timeout(std::time::Duration::from_secs(5), shutdown)
        .await
        .expect("shutdown settles")
        .expect("shutdown succeeds");

    let mut before = ExtensionEvent::BeforeAgentStart(BeforeAgentStartEvent {
        prompt: "hello".into(),
        trigger: "prompt".into(),
        preview: false,
        images: None,
        system_prompt: "base".into(),
        system_prompt_options: BuildSystemPromptOptions::default(),
    });
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        (api.registered.handlers[&EventKind::BeforeAgentStart][0])(&mut before, &ctx),
    )
    .await
    .expect("cancelled attach settles");
    assert!(matches!(result, Ok(EventResult::None)), "the turn goes on");
    let log = service_log(root.path());
    assert!(log.contains("without a result"), "{log}");
}

fn session_start_setup(
    root: &Path,
) -> (
    ExtensionApi,
    Arc<tokio::sync::Mutex<maho_ext_mcp::service::McpService>>,
    ExtensionContext,
) {
    let mut ctx = context();
    ctx.cwd = root.into();
    ctx.agent_dir = root.into();
    let registered = LoadedExtension::new("builtin:mcp", root.into(), SourceInfo::default());
    let mut api = ExtensionApi::new(
        registered,
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    let service = maho_ext_mcp::index::register_mcp_lifecycle(
        &mut api,
        Arc::new(HostMcpRegistry::default()),
        1,
    );
    (api, service, ctx)
}

fn session_start_event() -> ExtensionEvent {
    ExtensionEvent::SessionStart(SessionStartEvent {
        sizes_only: false,
        reason: SessionReason::New,
        initial_model_provenance: None,
        previous_session_file: None,
        attended: None,
    })
}

fn turn_event() -> ExtensionEvent {
    ExtensionEvent::BeforeAgentStart(BeforeAgentStartEvent {
        prompt: "hello".into(),
        trigger: "prompt".into(),
        preview: false,
        images: None,
        system_prompt: "base".into(),
        system_prompt_options: BuildSystemPromptOptions::default(),
    })
}

/// index.ts `void work`: session_start returns while its attach still waits for the service, and the
/// next turn's prompt preparation waits for that attach and reports its outcome.
#[tokio::test]
async fn session_start_returns_before_its_attach_and_its_failure_is_logged() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("mcp.json"), "{ invalid").unwrap();
    let (api, service, ctx) = session_start_setup(root.path());
    let guard = service.lock().await;
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        (api.registered.handlers[&EventKind::SessionStart][0])(&mut session_start_event(), &ctx),
    )
    .await
    .expect("session_start does not wait for the attach")
    .expect("session_start succeeds");
    drop(guard);
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        (api.registered.handlers[&EventKind::BeforeAgentStart][0])(&mut turn_event(), &ctx),
    )
    .await
    .expect("attach settles");
    assert!(matches!(result, Ok(EventResult::None)), "the turn goes on");
    let log = service_log(root.path());
    assert!(log.contains("mcp.session_start"), "{log}");
    assert!(log.contains("mcp.before_agent_start"), "{log}");
    assert!(log.contains("Invalid MCP config"), "{log}");
}

#[tokio::test]
async fn shutdown_cancels_a_session_start_attach_waiting_for_the_service() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("mcp.json"), "{}").unwrap();
    let (api, service, ctx) = session_start_setup(root.path());
    let guard = service.lock().await;
    (api.registered.handlers[&EventKind::SessionStart][0])(&mut session_start_event(), &ctx)
        .await
        .expect("session_start starts the attach");
    let mut shutdown = ExtensionEvent::SessionShutdown(SessionShutdownEvent {
        reason: SessionReason::New,
        target_session_file: None,
        signal: None,
    });
    let shutdown = (api.registered.handlers[&EventKind::SessionShutdown][0])(&mut shutdown, &ctx);
    drop(guard);
    tokio::time::timeout(std::time::Duration::from_secs(5), shutdown)
        .await
        .expect("shutdown settles")
        .expect("shutdown succeeds");
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        (api.registered.handlers[&EventKind::BeforeAgentStart][0])(&mut turn_event(), &ctx),
    )
    .await
    .expect("cancelled attach settles");
    assert!(matches!(result, Ok(EventResult::None)), "the turn goes on");
    let log = service_log(root.path());
    assert!(log.contains("without a result"), "{log}");
}

/// A text `-p` run cannot show `/mcp`, so it names each server that could not start while it still
/// runs, and its end does not repeat them. JSON mode reports nothing here, as before.
#[tokio::test]
async fn a_text_print_run_names_each_server_that_could_not_start() {
    let stderr = crate::modern_schema_validation::Warnings::capture().await;
    for (mode, expected) in [(ExtensionMode::Print, 1), (ExtensionMode::Json, 0)] {
        stderr.text.lock().unwrap().clear();
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("mcp.json"),
            json!({"mcpServers":{
                "gone-a":{"command":"mhc-no-such-mcp-a"},
                "gone-b":{"command":"mhc-no-such-mcp-b"},
                "gone-off":{"command":"mhc-no-such-mcp-off","enabled":false},
            }})
            .to_string(),
        )
        .unwrap();
        let (api, service, mut ctx) = session_start_setup(root.path());
        ctx.mode = mode;
        (api.registered.handlers[&EventKind::SessionStart][0])(&mut session_start_event(), &ctx)
            .await
            .expect("session_start starts the attach");
        (api.registered.handlers[&EventKind::BeforeAgentStart][0])(&mut turn_event(), &ctx)
            .await
            .expect("the turn goes on");
        let connects = service.lock().await.deferred_attach();
        assert_eq!(
            connects.wait(std::time::Duration::from_secs(30)).await,
            maho_ext_mcp::startup_race::McpStartupRaceResult::Settled
        );
        if mode == ExtensionMode::Print {
            tokio::time::timeout(std::time::Duration::from_secs(30), async {
                while !["gone-a", "gone-b"]
                    .iter()
                    .all(|name| stderr.text.lock().unwrap().contains(name))
                {
                    stderr.written.notified().await;
                }
            })
            .await
            .expect("both servers are named before the run ends");
        }
        let mut shutdown = ExtensionEvent::SessionShutdown(SessionShutdownEvent {
            reason: SessionReason::Quit,
            target_session_file: None,
            signal: None,
        });
        (api.registered.handlers[&EventKind::SessionShutdown][0])(&mut shutdown, &ctx)
            .await
            .expect("shutdown succeeds");
        let text = stderr.text.lock().unwrap().clone();
        for name in ["a", "b"] {
            let start = format!("MCP server gone-{name} failed during connect: ");
            let command = format!("command not found: mhc-no-such-mcp-{name}; Install the command");
            let named = text
                .lines()
                .filter(|line| line.starts_with(&start) && line.contains(&command))
                .count();
            assert_eq!(named, expected, "{mode:?}: {text}");
        }
        assert_eq!(
            text.matches("gone-").count(),
            2 * expected,
            "{mode:?}: {text}"
        );
    }
}

#[tokio::test]
async fn direct_before_agent_start_does_not_reattach_after_attach_failure() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("mcp.json"), "{ invalid").unwrap();
    let mut ctx = context();
    ctx.cwd = root.path().into();
    ctx.agent_dir = root.path().into();
    let registered = LoadedExtension::new("builtin:mcp", root.path().into(), SourceInfo::default());
    let mut api = ExtensionApi::new(
        registered,
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    let service = maho_ext_mcp::index::register_mcp_lifecycle(
        &mut api,
        Arc::new(HostMcpRegistry::default()),
        1,
    );
    let mut before = turn_event();
    let handler = &api.registered.handlers[&EventKind::BeforeAgentStart][0];
    // upstream: the turn's own attach fails once; its error is logged and the turn goes on.
    assert!(matches!(
        handler(&mut before, &ctx).await,
        Ok(EventResult::None)
    ));
    std::fs::write(root.path().join("mcp.json"), "{}").unwrap();
    assert!(matches!(
        handler(&mut before, &ctx).await,
        Ok(EventResult::None)
    ));
    assert!(service.lock().await.config.is_none(), "no second attach");
    assert_eq!(
        service_log(root.path())
            .matches("Invalid MCP config")
            .count(),
        2
    );
}

fn instructions_turn_setup(
    root: &Path,
) -> (
    ExtensionApi,
    Arc<tokio::sync::Mutex<maho_ext_mcp::service::McpService>>,
    ExtensionContext,
    ExtensionEvent,
) {
    std::fs::write(root.join("mcp.json"), "{}").unwrap();
    let mut ctx = context();
    ctx.cwd = root.into();
    ctx.agent_dir = root.into();
    let registered = LoadedExtension::new("builtin:mcp", root.into(), SourceInfo::default());
    let mut api = ExtensionApi::new(
        registered,
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    let service = maho_ext_mcp::index::register_mcp_lifecycle(
        &mut api,
        Arc::new(HostMcpRegistry::default()),
        1,
    );
    let before = ExtensionEvent::BeforeAgentStart(BeforeAgentStartEvent {
        prompt: "hello".into(),
        trigger: "prompt".into(),
        preview: false,
        images: None,
        system_prompt: "base".into(),
        system_prompt_options: BuildSystemPromptOptions::default(),
    });
    (api, service, ctx, before)
}

#[tokio::test]
async fn before_agent_start_does_not_wait_behind_a_held_service_lock() {
    let root = tempfile::tempdir().unwrap();
    let (api, service, ctx, mut before) = instructions_turn_setup(root.path());
    let handler = &api.registered.handlers[&EventKind::BeforeAgentStart][0];
    handler(&mut before, &ctx)
        .await
        .expect("the first turn attaches");

    // A deferred registration or tools-changed refresh holds the service lock across its awaits; the
    // next turn composes the known instructions instead of waiting for it (upstream index.ts).
    let held = service.lock().await;
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        handler(&mut before, &ctx),
    )
    .await
    .expect("the turn must not wait for the held service lock")
    .expect("the turn composes its prompt");
    assert!(matches!(result, EventResult::BeforeAgentStart(_)));
    drop(held);
}

#[tokio::test]
async fn before_agent_start_waits_for_a_held_lock_before_the_first_rebuild() {
    let root = tempfile::tempdir().unwrap();
    let (api, service, ctx, mut before) = instructions_turn_setup(root.path());
    // A preview starts no attach, so the only step that can hold this turn is the wait for the lock.
    if let ExtensionEvent::BeforeAgentStart(event) = &mut before {
        event.preview = true;
    }
    let handler = &api.registered.handlers[&EventKind::BeforeAgentStart][0];
    // No rebuild has set the kept block yet: the turn waits for the lock, as upstream awaits the
    // service, instead of sending a prompt without the instructions.
    let held = service.lock().await;
    let turn = handler(&mut before, &ctx);
    tokio::pin!(turn);
    for _ in 0..20 {
        assert!(futures::poll!(&mut turn).is_pending());
        tokio::task::yield_now().await;
    }
    drop(held);
    let result = tokio::time::timeout(std::time::Duration::from_secs(30), turn)
        .await
        .expect("the turn proceeds once the lock is released")
        .expect("the turn composes its prompt");
    assert!(
        matches!(result, EventResult::BeforeAgentStart(_)),
        "the turn composes the MCP block after the lock is released"
    );
}

#[test]
fn kept_instructions_are_unknown_until_the_first_rebuild() {
    use maho_ext_mcp::instructions::McpInstructionsCache;
    assert_eq!(McpInstructionsCache::default().current(), None);
    let block = "<mcp_instructions server=\"fx\">\nuse fx\n</mcp_instructions>".to_owned();
    assert_eq!(
        McpInstructionsCache::new(block.clone(), Vec::new()).current(),
        Some(block)
    );
    let stale: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(|| false);
    assert_eq!(
        McpInstructionsCache::new(String::new(), vec![stale]).current(),
        None
    );
}

#[tokio::test]
async fn session_shutdown_does_not_wait_for_a_background_job_holding_the_service_lock() {
    let root = tempfile::tempdir().unwrap();
    let (api, service, ctx, mut before) = instructions_turn_setup(root.path());
    let handler = &api.registered.handlers[&EventKind::BeforeAgentStart][0];
    handler(&mut before, &ctx)
        .await
        .expect("the first turn attaches");
    // A late registration or tools-changed refresh: holds the service lock across a server round
    // trip that does not finish before the session shuts down.
    let cancel = service.lock().await.background_cancel();
    let (locked_send, locked) = tokio::sync::oneshot::channel();
    let held = service.clone();
    let job = tokio::spawn(cancel.cancellable(async move {
        let _guard = held.lock_owned().await;
        locked_send.send(()).unwrap();
        std::future::pending::<()>().await;
    }));
    locked.await.unwrap();
    let mut shutdown = ExtensionEvent::SessionShutdown(SessionShutdownEvent {
        reason: SessionReason::New,
        target_session_file: None,
        signal: None,
    });
    let dispose = &api.registered.handlers[&EventKind::SessionShutdown][0];
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        dispose(&mut shutdown, &ctx),
    )
    .await
    .expect("the dispose must not queue behind the background job")
    .expect("the dispose succeeds");
    assert_eq!(job.await.unwrap(), None);
}

#[tokio::test]
async fn session_start_registers_direct_mode_mcp_tools_into_the_real_session() {
    use maho_ai::providers::faux::{
        FauxAssistantMessageOptions, RegisterFauxProviderOptions, faux_assistant_message,
        faux_provider, faux_streams,
    };
    use maho_core::agent_session::{
        AgentSession, AgentSessionConfig, ExtensionBindings, PromptOptions,
    };
    let temp = tempfile::tempdir().unwrap();
    let cwd: PathBuf = temp.path().to_path_buf();
    seed_direct_server(&cwd);
    let provider = faux_provider(RegisterFauxProviderOptions {
        api: Some("faux".into()),
        tokens_per_second: Some(0.0),
        ..Default::default()
    })
    .expect("valid faux provider");
    let model = provider.get_model(Some("faux-1")).expect("faux-1 model");
    provider.set_responses(vec![
        faux_assistant_message(
            vec![ContentBlock::text("ok")],
            FauxAssistantMessageOptions {
                timestamp: Some(0),
                ..Default::default()
            },
        )
        .into(),
    ]);
    let streams = faux_streams(provider.core.clone());
    let stream_fn: maho_agent::types::StreamFn = Arc::new(move |model, context, options| {
        streams.stream_simple(model, context, options.map(|options| options.simple))
    });
    let runtime = maho_core::model_runtime::ModelRuntime::create_sync(
        maho_core::model_runtime::CreateModelRuntimeOptions {
            models_path: Some(cwd.join("models.json")),
            auth_path: Some(cwd.join("auth.json")),
            providers: Some(vec![provider.provider.clone()]),
            ..Default::default()
        },
    )
    .expect("valid model runtime");
    let cwd_string = cwd.to_string_lossy().into_owned();
    let session = AgentSession::new(AgentSessionConfig {
        agent: maho_agent::Agent::new(maho_agent::AgentOptions {
            initial_state: Some(maho_agent::agent::PartialAgentState {
                model: Some(model),
                ..Default::default()
            }),
            stream_fn: Some(stream_fn),
            ..Default::default()
        }),
        session_manager: maho_core::session_manager::SessionManager::in_memory(
            &cwd_string,
            None,
            None,
        ),
        settings_manager: maho_core::settings_manager::SettingsManager::from_storage(
            Box::new(maho_core::settings_manager::InMemorySettingsStorage::default()),
            false,
        ),
        cwd: cwd_string.clone(),
        agent_dir: Some(cwd_string),
        fallback_now: Some(Arc::new(|| 0.0)),
        retry_random: Some(Arc::new(|| 0.5)),
        scoped_models: Vec::new(),
        favorite_models: Vec::new(),
        flag_values: Default::default(),
        custom_tools: Vec::new(),
        model_runtime: Some(runtime),
        model_registry: None,
        uses_default_stream_function: Some(false),
        initial_active_tool_names: None,
        default_tool_names: None,
        eval_only_tool_names: None,
        allowed_tool_names: None,
        excluded_tool_names: None,
        base_tools_override: None,
        session_start_event: None,
        auto_title_sessions: Some(false),
    })
    .unwrap();
    let registry = Arc::new(HostMcpRegistry::default());
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::from_static(
            vec![Box::new(McpExtension {
                registry: registry.clone(),
            })],
            context(),
        ))
        .await;
    session.bind_extensions(ExtensionBindings::default()).await;
    session
        .prompt("hi", PromptOptions::default())
        .await
        .unwrap();
    let exposed = session.get_active_tool_names();
    assert!(
        exposed.iter().any(|name| name == "mcp_fx_alpha"),
        "expected the cached direct-mode MCP tool to be exposed through the real session, saw {exposed:?}"
    );
    session.dispose().await;
    registry.dispose().await.unwrap();
}

#[tokio::test]
async fn session_start_attach_publishes_live_mcp_status_to_the_bound_subscriber_and_stops_after_unsubscribe()
 {
    use maho_ai::providers::faux::{
        FauxAssistantMessageOptions, RegisterFauxProviderOptions, faux_assistant_message,
        faux_provider, faux_streams,
    };
    use maho_core::agent_session::{
        AgentSession, AgentSessionConfig, ExtensionBindings, PromptOptions,
    };
    use maho_ext_mcp::service_types::McpWireStatusSnapshot;
    let temp = tempfile::tempdir().unwrap();
    let cwd: PathBuf = temp.path().to_path_buf();
    seed_direct_server(&cwd);
    let provider = faux_provider(RegisterFauxProviderOptions {
        api: Some("faux".into()),
        tokens_per_second: Some(0.0),
        ..Default::default()
    })
    .expect("valid faux provider");
    let model = provider.get_model(Some("faux-1")).expect("faux-1 model");
    provider.set_responses(vec![
        faux_assistant_message(
            vec![ContentBlock::text("ok")],
            FauxAssistantMessageOptions {
                timestamp: Some(0),
                ..Default::default()
            },
        )
        .into(),
    ]);
    let streams = faux_streams(provider.core.clone());
    let stream_fn: maho_agent::types::StreamFn = Arc::new(move |model, context, options| {
        streams.stream_simple(model, context, options.map(|options| options.simple))
    });
    let runtime = maho_core::model_runtime::ModelRuntime::create_sync(
        maho_core::model_runtime::CreateModelRuntimeOptions {
            models_path: Some(cwd.join("models.json")),
            auth_path: Some(cwd.join("auth.json")),
            providers: Some(vec![provider.provider.clone()]),
            ..Default::default()
        },
    )
    .expect("valid model runtime");
    let cwd_string = cwd.to_string_lossy().into_owned();
    let session = AgentSession::new(AgentSessionConfig {
        agent: maho_agent::Agent::new(maho_agent::AgentOptions {
            initial_state: Some(maho_agent::agent::PartialAgentState {
                model: Some(model),
                ..Default::default()
            }),
            stream_fn: Some(stream_fn),
            ..Default::default()
        }),
        session_manager: maho_core::session_manager::SessionManager::in_memory(
            &cwd_string,
            None,
            None,
        ),
        settings_manager: maho_core::settings_manager::SettingsManager::from_storage(
            Box::new(maho_core::settings_manager::InMemorySettingsStorage::default()),
            false,
        ),
        cwd: cwd_string.clone(),
        agent_dir: Some(cwd_string),
        fallback_now: Some(Arc::new(|| 0.0)),
        retry_random: Some(Arc::new(|| 0.5)),
        scoped_models: Vec::new(),
        favorite_models: Vec::new(),
        flag_values: Default::default(),
        custom_tools: Vec::new(),
        model_runtime: Some(runtime),
        model_registry: None,
        uses_default_stream_function: Some(false),
        initial_active_tool_names: None,
        default_tool_names: None,
        eval_only_tool_names: None,
        allowed_tool_names: None,
        excluded_tool_names: None,
        base_tools_override: None,
        session_start_event: None,
        auto_title_sessions: Some(false),
    })
    .unwrap();
    let registry = Arc::new(HostMcpRegistry::default());
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::from_static(
            vec![Box::new(McpExtension {
                registry: registry.clone(),
            })],
            context(),
        ))
        .await;
    let (send, mut receive) = tokio::sync::mpsc::unbounded_channel::<McpWireStatusSnapshot>();
    let subscription = session
        .bind_mcp_wire_status::<McpWireStatusSnapshot>(Arc::new(move |snapshot| {
            let _ = send.send(snapshot.clone());
        }))
        .await
        .expect("runner bound");
    session.bind_extensions(ExtensionBindings::default()).await;
    session
        .prompt("hi", PromptOptions::default())
        .await
        .unwrap();
    let snapshot = tokio::time::timeout(std::time::Duration::from_secs(5), receive.recv())
        .await
        .expect("attach publish within deadline")
        .expect("subscription alive");
    assert!(
        snapshot.servers.iter().any(|server| server.name == "fx"),
        "expected the attach publisher to deliver the session snapshot, saw {:?}",
        snapshot
            .servers
            .iter()
            .map(|server| server.name.clone())
            .collect::<Vec<_>>()
    );
    // The live receive proves the erased publication landed; the session's retention subscription
    // (installed at runner bind) must also have caught the same erased Arc, so a late bind replays it.
    let retained = session
        .mcp_wire_status_snapshot::<McpWireStatusSnapshot>()
        .expect("retention caught the erased publication");
    assert!(retained.servers.iter().any(|server| server.name == "fx"));
    let (late_send, mut late_receive) =
        tokio::sync::mpsc::unbounded_channel::<McpWireStatusSnapshot>();
    let late_subscription = session
        .bind_mcp_wire_status::<McpWireStatusSnapshot>(Arc::new(move |snapshot| {
            let _ = late_send.send(snapshot.clone());
        }))
        .await
        .expect("runner bound");
    let replayed = late_receive
        .try_recv()
        .expect("a late bind replays the retained snapshot synchronously");
    assert!(replayed.servers.iter().any(|server| server.name == "fx"));
    drop(late_subscription);
    drop(subscription);
    let _ = session
        .publish_mcp_wire_status(&McpWireStatusSnapshot::default())
        .await;
    assert!(
        receive.try_recv().is_err(),
        "an unsubscribed consumer must receive nothing"
    );
    session.dispose().await;
    registry.dispose().await.unwrap();
}

/// Records the service the lifecycle registers, so a test can inspect whether session_start attached it.
struct RecordingMcpExtension {
    registry: Arc<HostMcpRegistry>,
    service:
        Arc<std::sync::Mutex<Option<Arc<tokio::sync::Mutex<maho_ext_mcp::service::McpService>>>>>,
    /// The lifecycle's prompt preparation and the session_start context, so a test can wait for the
    /// background session_start attach with a preview (which starts no attach of its own).
    before: Arc<std::sync::Mutex<Option<(ExtensionHandler, ExtensionContext)>>>,
}
impl Extension for RecordingMcpExtension {
    fn register(&self, api: &mut ExtensionApi) {
        let service = maho_ext_mcp::index::register_mcp_lifecycle(api, self.registry.clone(), 1);
        *self.service.lock().unwrap() = Some(service);
        let handler = api.registered.handlers[&EventKind::BeforeAgentStart][0].clone();
        let before = self.before.clone();
        api.on(
            EventKind::SessionStart,
            Arc::new(move |_, ctx| {
                *before.lock().unwrap() = Some((handler.clone(), ctx.clone()));
                Box::pin(async { Ok(EventResult::None) })
            }),
        );
    }
}

/// Registers the MCP lifecycle and records every bus a factory run received, so a test can keep the
/// pre-reload runtime's bus the way the old runtime's background workers do.
struct CapturingMcpExtension {
    registry: Arc<HostMcpRegistry>,
    buses: Arc<std::sync::Mutex<Vec<EventBus>>>,
}
impl Extension for CapturingMcpExtension {
    fn register(&self, api: &mut ExtensionApi) {
        self.buses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(api.events.clone());
        maho_ext_mcp::index::register_mcp_lifecycle(api, self.registry.clone(), 1);
    }
}

#[tokio::test]
async fn sizes_only_session_start_skips_the_builtin_mcp_attach() {
    // agent-session.ts emits `sizesOnly: true` for a sizes-only startup; index.ts returns before attach.
    use maho_core::agent_session::{AgentSession, AgentSessionConfig, ExtensionBindings};
    for sizes_only in [true, false] {
        let temp = tempfile::tempdir().unwrap();
        let cwd: PathBuf = temp.path().to_path_buf();
        seed_direct_server(&cwd);
        let cwd_string = cwd.to_string_lossy().into_owned();
        use maho_ai::providers::faux::{RegisterFauxProviderOptions, faux_provider, faux_streams};
        let provider = faux_provider(RegisterFauxProviderOptions {
            api: Some("faux".into()),
            tokens_per_second: Some(0.0),
            ..Default::default()
        })
        .expect("valid faux provider");
        let model = provider.get_model(Some("faux-1")).expect("faux-1 model");
        let streams = faux_streams(provider.core.clone());
        let stream_fn: maho_agent::types::StreamFn = Arc::new(move |model, context, options| {
            streams.stream_simple(model, context, options.map(|options| options.simple))
        });
        let runtime = maho_core::model_runtime::ModelRuntime::create_sync(
            maho_core::model_runtime::CreateModelRuntimeOptions {
                models_path: Some(cwd.join("models.json")),
                auth_path: Some(cwd.join("auth.json")),
                providers: Some(vec![provider.provider.clone()]),
                ..Default::default()
            },
        )
        .expect("valid model runtime");
        let session = AgentSession::new(AgentSessionConfig {
            agent: maho_agent::Agent::new(maho_agent::AgentOptions {
                initial_state: Some(maho_agent::agent::PartialAgentState {
                    model: Some(model),
                    ..Default::default()
                }),
                stream_fn: Some(stream_fn),
                ..Default::default()
            }),
            session_manager: maho_core::session_manager::SessionManager::in_memory(
                &cwd_string,
                None,
                None,
            ),
            settings_manager: maho_core::settings_manager::SettingsManager::from_storage(
                Box::new(maho_core::settings_manager::InMemorySettingsStorage::default()),
                false,
            ),
            cwd: cwd_string.clone(),
            agent_dir: Some(cwd_string),
            fallback_now: Some(Arc::new(|| 0.0)),
            retry_random: Some(Arc::new(|| 0.5)),
            scoped_models: Vec::new(),
            favorite_models: Vec::new(),
            flag_values: Default::default(),
            custom_tools: Vec::new(),
            model_runtime: Some(runtime),
            model_registry: None,
            uses_default_stream_function: Some(false),
            initial_active_tool_names: None,
            default_tool_names: None,
            eval_only_tool_names: None,
            allowed_tool_names: None,
            excluded_tool_names: None,
            base_tools_override: None,
            session_start_event: None,
            auto_title_sessions: Some(false),
        })
        .unwrap();
        let registry = Arc::new(HostMcpRegistry::default());
        let recorded = Arc::new(std::sync::Mutex::new(None));
        let before = Arc::new(std::sync::Mutex::new(None));
        session
            .set_extension_runner(maho_ext_host::ExtensionRunner::from_static(
                vec![Box::new(RecordingMcpExtension {
                    registry: registry.clone(),
                    service: recorded.clone(),
                    before: before.clone(),
                })],
                context(),
            ))
            .await;
        session
            .bind_extensions(ExtensionBindings {
                sizes_only,
                ..Default::default()
            })
            .await;
        let service = recorded
            .lock()
            .unwrap()
            .clone()
            .expect("lifecycle registered");
        let (handler, ctx) = before.lock().unwrap().clone().expect("session started");
        let mut preview = turn_event();
        if let ExtensionEvent::BeforeAgentStart(event) = &mut preview {
            event.preview = true;
        }
        handler(&mut preview, &ctx)
            .await
            .expect("the preview waits for the session_start attach");
        let attached = service.lock().await.config.is_some();
        assert_eq!(attached, !sizes_only, "sizes_only={sizes_only}");
        session.dispose().await;
        registry.dispose().await.unwrap();
    }
}

#[tokio::test]
async fn wire_status_published_by_the_pre_reload_runtime_is_dropped_without_panicking() {
    use maho_ai::providers::faux::{RegisterFauxProviderOptions, faux_provider, faux_streams};
    use maho_core::agent_session::{AgentSession, AgentSessionConfig};
    use maho_ext_mcp::service_types::{
        McpWireAuthStatus, McpWireStatusServer, McpWireStatusSnapshot,
    };
    let temp = tempfile::tempdir().unwrap();
    let cwd_string = temp.path().to_string_lossy().into_owned();
    let provider = faux_provider(RegisterFauxProviderOptions {
        api: Some("faux".into()),
        tokens_per_second: Some(0.0),
        ..Default::default()
    })
    .expect("valid faux provider");
    let model = provider.get_model(Some("faux-1")).expect("faux-1 model");
    let streams = faux_streams(provider.core.clone());
    let stream_fn: maho_agent::types::StreamFn = Arc::new(move |model, context, options| {
        streams.stream_simple(model, context, options.map(|options| options.simple))
    });
    let runtime = maho_core::model_runtime::ModelRuntime::create_sync(
        maho_core::model_runtime::CreateModelRuntimeOptions {
            models_path: Some(temp.path().join("models.json")),
            auth_path: Some(temp.path().join("auth.json")),
            providers: Some(vec![provider.provider.clone()]),
            ..Default::default()
        },
    )
    .expect("valid model runtime");
    let session = AgentSession::new(AgentSessionConfig {
        agent: maho_agent::Agent::new(maho_agent::AgentOptions {
            initial_state: Some(maho_agent::agent::PartialAgentState {
                model: Some(model),
                ..Default::default()
            }),
            stream_fn: Some(stream_fn),
            ..Default::default()
        }),
        session_manager: maho_core::session_manager::SessionManager::in_memory(
            &cwd_string,
            None,
            None,
        ),
        settings_manager: maho_core::settings_manager::SettingsManager::from_storage(
            Box::new(maho_core::settings_manager::InMemorySettingsStorage::default()),
            false,
        ),
        cwd: cwd_string.clone(),
        agent_dir: Some(cwd_string),
        fallback_now: Some(Arc::new(|| 0.0)),
        retry_random: Some(Arc::new(|| 0.5)),
        scoped_models: Vec::new(),
        favorite_models: Vec::new(),
        flag_values: Default::default(),
        custom_tools: Vec::new(),
        model_runtime: Some(runtime),
        model_registry: None,
        uses_default_stream_function: Some(false),
        initial_active_tool_names: None,
        default_tool_names: None,
        eval_only_tool_names: None,
        allowed_tool_names: None,
        excluded_tool_names: None,
        base_tools_override: None,
        session_start_event: None,
        auto_title_sessions: Some(false),
    })
    .unwrap();
    let registry = Arc::new(HostMcpRegistry::default());
    let buses = Arc::new(std::sync::Mutex::new(Vec::new()));
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::from_static(
            vec![Box::new(CapturingMcpExtension {
                registry: registry.clone(),
                buses: buses.clone(),
            })],
            context(),
        ))
        .await;
    // Given a session whose MCP runtime was replaced by a config reload
    assert!(!session.reload().await.expect("reload").cancelled);
    let (stale, _live) = {
        let buses = buses.lock().unwrap();
        assert_eq!(
            buses.len(),
            2,
            "the reload must re-run the MCP factory on a fresh runtime"
        );
        (buses[0].clone(), buses[1].clone())
    };
    let (send, mut receive) = tokio::sync::mpsc::unbounded_channel::<McpWireStatusSnapshot>();
    let subscription = session
        .bind_mcp_wire_status::<McpWireStatusSnapshot>(Arc::new(move |snapshot| {
            let _ = send.send(snapshot.clone());
        }))
        .await
        .expect("runner bound");
    // When an old-runtime worker publishes its wire status after the reload
    let snapshot = McpWireStatusSnapshot {
        servers: vec![McpWireStatusServer {
            name: "stale".into(),
            server_info: None,
            last_error: None,
            tools: Vec::new(),
            resources: Vec::new(),
            resource_templates: Vec::new(),
            auth_status: McpWireAuthStatus::Unsupported,
            status: None,
        }],
    };
    let worker =
        tokio::spawn(async move { maho_ext_mcp::index::publish_wire_status(&stale, &snapshot) });
    // Then the worker finishes without panicking, reports the stale runtime as its typed outcome,
    // and the stale snapshot reaches no live consumer
    let joined = worker.await;
    assert!(
        joined.is_ok(),
        "publishing on the stale runtime panicked: {joined:?}"
    );
    assert!(
        format!("{joined:?}").contains("stale after session replacement or reload"),
        "expected the stale-runtime failure as the publish outcome, got {joined:?}"
    );
    assert!(
        receive.try_recv().is_err(),
        "a stale-runtime snapshot must not reach the live session"
    );
    assert!(
        session
            .mcp_wire_status_snapshot::<McpWireStatusSnapshot>()
            .is_none_or(|retained| retained.servers.iter().all(|server| server.name != "stale"))
    );
    drop(subscription);
    session.dispose().await;
    registry.dispose().await.unwrap();
}

/// A first turn does not wait for a server still connecting after the startup race (upstream index.ts
/// before_agent_start): the late connect registers its tools afterwards and its instructions join the next turn.
#[tokio::test]
async fn first_turn_does_not_wait_for_a_slow_server_whose_tools_and_instructions_land_later() {
    use axum::response::IntoResponse;
    let (release, released) = tokio::sync::watch::channel(false);
    let app = axum::Router::new().route(
        "/mcp",
        axum::routing::post(move |axum::Json(request): axum::Json<serde_json::Value>| {
            let mut released = released.clone();
            async move {
                let method = request.get("method").and_then(serde_json::Value::as_str);
                if method == Some("server/discover") {
                    return axum::Json(json!({"jsonrpc": "2.0", "id": request["id"],
                            "error": {"code": -32601, "message": "Method not found"}}))
                    .into_response();
                }
                if request.get("id").is_none() {
                    return axum::http::StatusCode::ACCEPTED.into_response();
                }
                let result = match method {
                    Some("initialize") => {
                        // The slow server answers only once the test releases it.
                        let _ = released.wait_for(|ready| *ready).await;
                        json!({"protocolVersion": "2025-11-25", "capabilities": {"tools": {}},
                                "serverInfo": {"name": "slow", "version": "1"},
                                "instructions": "late slow instructions"})
                    }
                    Some("tools/list") => {
                        json!({"tools": [{"name": "probe", "inputSchema": {"type": "object"}}]})
                    }
                    Some("prompts/list") => json!({"prompts": []}),
                    Some("resources/list") => json!({"resources": []}),
                    Some("resources/templates/list") => json!({"resourceTemplates": []}),
                    _ => json!({}),
                };
                axum::Json(json!({"jsonrpc": "2.0", "id": request["id"], "result": result}))
                    .into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });
    let temp = tempfile::tempdir().unwrap();
    let cwd: PathBuf = temp.path().to_path_buf();
    std::fs::write(
        cwd.join("mcp.json"),
        // upstream races every attach with `deadlineMs: 0`: a long `startupTimeoutMs` does not hold
        // the attach (and with it the first turn) for the connect.
        json!({"mcpServers": {"slow": {"type": "http", "url": url, "auth": false,
            "exposure": "direct", "connectTimeoutMs": 10000, "startupTimeoutMs": 60000}}})
        .to_string(),
    )
    .unwrap();
    use maho_ai::providers::faux::{
        FauxAssistantMessageOptions, RegisterFauxProviderOptions, faux_assistant_message,
        faux_provider, faux_streams,
    };
    use maho_core::agent_session::{
        AgentSession, AgentSessionConfig, ExtensionBindings, PromptOptions,
    };
    let provider = faux_provider(RegisterFauxProviderOptions {
        api: Some("faux".into()),
        tokens_per_second: Some(0.0),
        ..Default::default()
    })
    .expect("valid faux provider");
    let model = provider.get_model(Some("faux-1")).expect("faux-1 model");
    provider.set_responses(vec![
        faux_assistant_message(
            vec![ContentBlock::text("ok")],
            FauxAssistantMessageOptions {
                timestamp: Some(0),
                ..Default::default()
            },
        )
        .into(),
        faux_assistant_message(
            vec![ContentBlock::text("ok")],
            FauxAssistantMessageOptions {
                timestamp: Some(0),
                ..Default::default()
            },
        )
        .into(),
    ]);
    let streams = faux_streams(provider.core.clone());
    // The session's active tools at each provider request, in order.
    let offered: Arc<std::sync::Mutex<Vec<Vec<String>>>> = Arc::default();
    // Cleared before the session is disposed, so it does not keep the session alive.
    let active_tools: Arc<std::sync::Mutex<Option<AgentSession>>> = Arc::default();
    let (record, active) = (offered.clone(), active_tools.clone());
    let stream_fn: maho_agent::types::StreamFn = Arc::new(move |model, context, options| {
        record.lock().unwrap().push(
            active
                .lock()
                .unwrap()
                .as_ref()
                .map(AgentSession::get_active_tool_names)
                .unwrap_or_default(),
        );
        streams.stream_simple(model, context, options.map(|options| options.simple))
    });
    let runtime = maho_core::model_runtime::ModelRuntime::create_sync(
        maho_core::model_runtime::CreateModelRuntimeOptions {
            models_path: Some(cwd.join("models.json")),
            auth_path: Some(cwd.join("auth.json")),
            providers: Some(vec![provider.provider.clone()]),
            ..Default::default()
        },
    )
    .expect("valid model runtime");
    let cwd_string = cwd.to_string_lossy().into_owned();
    let session = AgentSession::new(AgentSessionConfig {
        agent: maho_agent::Agent::new(maho_agent::AgentOptions {
            initial_state: Some(maho_agent::agent::PartialAgentState {
                model: Some(model),
                ..Default::default()
            }),
            stream_fn: Some(stream_fn),
            ..Default::default()
        }),
        session_manager: maho_core::session_manager::SessionManager::in_memory(
            &cwd_string,
            None,
            None,
        ),
        settings_manager: maho_core::settings_manager::SettingsManager::from_storage(
            Box::new(maho_core::settings_manager::InMemorySettingsStorage::default()),
            false,
        ),
        cwd: cwd_string.clone(),
        agent_dir: Some(cwd_string),
        fallback_now: Some(Arc::new(|| 0.0)),
        retry_random: Some(Arc::new(|| 0.5)),
        scoped_models: Vec::new(),
        favorite_models: Vec::new(),
        flag_values: Default::default(),
        custom_tools: Vec::new(),
        model_runtime: Some(runtime),
        model_registry: None,
        uses_default_stream_function: Some(false),
        initial_active_tool_names: None,
        default_tool_names: None,
        eval_only_tool_names: None,
        allowed_tool_names: None,
        excluded_tool_names: None,
        base_tools_override: None,
        session_start_event: None,
        auto_title_sessions: Some(false),
    })
    .unwrap();
    *active_tools.lock().unwrap() = Some(session.clone());
    let registry = Arc::new(HostMcpRegistry::default());
    let recorded = Arc::new(std::sync::Mutex::new(None));
    session
        .set_extension_runner(maho_ext_host::ExtensionRunner::from_static(
            vec![Box::new(RecordingMcpExtension {
                registry: registry.clone(),
                service: recorded.clone(),
                before: Arc::default(),
            })],
            context(),
        ))
        .await;
    session.bind_extensions(ExtensionBindings::default()).await;
    let service = recorded
        .lock()
        .unwrap()
        .clone()
        .expect("lifecycle registered");
    let has_probe = |session: &AgentSession| {
        session
            .get_active_tool_names()
            .iter()
            .any(|name| name == "mcp_slow_probe")
    };

    // Bounded well below MCP_ATTACH_SETTLE_TIMEOUT_MS, which the first turn used to wait out.
    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        session.prompt("hi", PromptOptions::default()),
    )
    .await
    .expect("the first turn must not wait for the slow connect")
    .unwrap();
    assert!(!has_probe(&session));

    let mut registrations = service.lock().await.on_registration_changed();
    release.send_replace(true);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !has_probe(&session) {
            registrations.changed().await.expect("service stays alive");
        }
    })
    .await
    .expect("the late connect registers its tools for the next request");
    // The next turn's BeforeAgentStart composes this block into its system prompt.
    let instructions =
        maho_ext_mcp::instructions::refresh_mcp_instructions_for_session(&*service.lock().await)
            .await;
    assert!(
        instructions.contains("late slow instructions"),
        "{instructions}"
    );
    // The deferred registration announces the late tool on the next provider request.
    session
        .prompt("again", PromptOptions::default())
        .await
        .unwrap();
    let offered = offered.lock().unwrap().clone();
    let probe = |tools: &Vec<String>| tools.iter().any(|name| name == "mcp_slow_probe");
    assert!(!probe(&offered[0]), "{offered:?}");
    assert!(offered.last().is_some_and(probe), "{offered:?}");
    active_tools.lock().unwrap().take();

    session.dispose().await;
    registry.dispose().await.unwrap();
    let _ = stop.send(());
    tokio::time::timeout(std::time::Duration::from_secs(5), server)
        .await
        .expect("stub stops in time")
        .unwrap();
}

#[tokio::test]
async fn session_start_attaches_the_servers_of_the_mcp_config_flag() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("session-mcp.json");
    std::fs::write(
        &file,
        json!({"mcpServers":{"goat":{"url":"http://127.0.0.1:9/mcp","enabled":false}}}).to_string(),
    )
    .unwrap();
    let (api, service, ctx) = session_start_setup(root.path());
    api.runtime.set_flag(
        maho_ext_mcp::index::MCP_CONFIG_FLAG,
        FlagValue::String(file.to_string_lossy().into_owned()),
    );
    (api.registered.handlers[&EventKind::SessionStart][0])(&mut session_start_event(), &ctx)
        .await
        .expect("session_start succeeds");
    let turn = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        (api.registered.handlers[&EventKind::BeforeAgentStart][0])(&mut turn_event(), &ctx),
    )
    .await
    .expect("attach settles");
    assert!(turn.is_ok(), "{:?}", turn.err().map(|error| error.message));
    let guard = service.lock().await;
    let server = &guard.config.as_ref().expect("attached").servers["goat"];
    assert_eq!(
        server.source,
        maho_ext_mcp::config_schema::McpServerSource::Flag
    );
    assert_eq!(server.source_path, file);
}
