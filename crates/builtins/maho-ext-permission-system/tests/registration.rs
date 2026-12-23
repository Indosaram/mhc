use crate::context_support::context_with_ui;
use maho_ext_api::{
    EventBus, EventKind, EventResult, Extension, ExtensionApi, ExtensionContext, ExtensionEvent,
    ExtensionFailure, ExtensionMode, ExtensionRuntime, ExtensionSessionActions,
    ExtensionSessionProfile, ExtensionUi, ExtensionUiDialogOptions, FlagValue, JsonValue,
    LoadedExtension, Model, ModelRegistry, NotificationType, SessionEntry, SessionManager,
    SourceInfo, Theme, ToolCallEvent, ToolCallEventResult, ToolDefinition, ToolPermissionRequest,
    ToolResult, ToolSessionManager, UiFuture,
};
use maho_ext_permission_system::{PermissionSystem, cli::parse_permission_flag_entries};
use serde_json::json;
use std::sync::{Arc, Mutex};

#[test]
fn registers_policy_flags_and_lifecycle() {
    let mut api = ExtensionApi::new(
        LoadedExtension::new("permission", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    PermissionSystem.register(&mut api);
    assert_eq!(
        api.registered
            .flags
            .iter()
            .map(|flag| flag.name.as_str())
            .collect::<Vec<_>>(),
        vec!["permission", "permission-preset"]
    );
    for kind in [
        EventKind::SessionStart,
        EventKind::ToolCall,
        EventKind::SessionShutdown,
    ] {
        assert_eq!(api.registered.handlers[&kind].len(), 1);
    }
}

struct TestSession(String);
impl ToolSessionManager for TestSession {
    fn session_id(&self) -> &str {
        &self.0
    }
    fn session_file(&self) -> Option<&std::path::Path> {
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

struct TestModels;
impl ModelRegistry for TestModels {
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
    fn get_api_key_for_provider<'a>(
        &'a self,
        _: &'a str,
    ) -> maho_ext_api::ExtensionFuture<'a, Option<String>> {
        Box::pin(async { Ok(None) })
    }
}

#[derive(Default)]
struct TestUi {
    /// Every notification, in order.
    notices: Mutex<Vec<(String, NotificationType)>>,
}
impl TestUi {
    fn notices(&self) -> Vec<(String, NotificationType)> {
        self.notices.lock().expect("notices").clone()
    }
}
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
    fn notify(&self, message: &str, kind: NotificationType) {
        let mut notices = self.notices.lock().expect("notices");
        notices.push((message.into(), kind));
    }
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
    ) -> maho_ext_api::ExtensionFuture<'_, JsonValue> {
        Box::pin(async { Ok(JsonValue::Null) })
    }
    fn theme(&self) -> Theme {
        Theme::default()
    }
}

struct TestSessionActions {
    active: Mutex<Vec<String>>,
}
impl ExtensionSessionActions for TestSessionActions {
    fn set_session_name(&self, _: &str) -> Result<(), ExtensionFailure> {
        panic!("unexpected session rename")
    }
    fn get_session_name(&self) -> Result<Option<String>, ExtensionFailure> {
        panic!("unexpected session name")
    }
    fn set_label(&self, _: &str, _: Option<&str>) -> Result<(), ExtensionFailure> {
        panic!("unexpected label")
    }
    fn execute_tool<'a>(
        &'a self,
        _: &'a str,
        _: JsonValue,
        _: maho_ext_api::ExecuteToolOptions,
    ) -> maho_ext_api::ExecuteToolFuture<'a> {
        panic!("unexpected execution")
    }
    fn refresh_tools(&self) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn register_removed_tool_hint(&self, _: &str, _: &str) -> Result<(), ExtensionFailure> {
        panic!("unexpected hint")
    }
    fn register_lazy_tool_activator(
        &self,
        _: maho_ext_api::LazyToolActivator,
    ) -> Result<(), ExtensionFailure> {
        panic!("unexpected activator")
    }
    fn get_commands(&self) -> Result<Vec<maho_ext_api::SlashCommandInfo>, ExtensionFailure> {
        panic!("unexpected commands")
    }
    fn set_model(&self, _: Model) -> maho_ext_api::ExtensionFuture<'_, bool> {
        panic!("unexpected model")
    }
    fn get_thinking_level(&self) -> Result<maho_ext_api::ThinkingLevel, ExtensionFailure> {
        panic!("unexpected thinking")
    }
    fn set_thinking_level(&self, _: maho_ext_api::ThinkingLevel) -> Result<(), ExtensionFailure> {
        panic!("unexpected thinking")
    }
    fn set_session_model(&self, _: Model) -> maho_ext_api::ExtensionFuture<'_, bool> {
        panic!("unexpected model")
    }
    fn set_session_thinking_level(
        &self,
        _: maho_ext_api::ThinkingLevel,
    ) -> Result<(), ExtensionFailure> {
        panic!("unexpected thinking")
    }
    fn set_session_fast_mode(&self, _: bool) -> Result<(), ExtensionFailure> {
        panic!("unexpected fast mode")
    }
    fn exec<'a>(
        &'a self,
        _: &'a str,
        _: &'a [String],
        _: &'a std::path::Path,
        _: maho_ext_api::ExecOptions,
    ) -> maho_ext_api::ExtensionFuture<'a, maho_ext_api::ExecResult> {
        panic!("unexpected process")
    }
    fn get_active_tools(&self) -> Result<Vec<String>, ExtensionFailure> {
        Ok(self.active.lock().expect("active tools lock").clone())
    }
    fn set_active_tools(&self, names: Vec<String>) -> Result<(), ExtensionFailure> {
        *self.active.lock().expect("active tools lock") = names;
        Ok(())
    }
}

#[tokio::test]
async fn custom_extension_permission_parser_integration_tool_call() {
    let project_dir = tempfile::tempdir().expect("tempdir");
    let ctx = ExtensionContext {
        ui: Arc::new(TestUi::default()),
        mode: ExtensionMode::Print,
        has_ui: false,
        cwd: project_dir.path().to_path_buf(),
        agent_dir: project_dir.path().join(".omo"),
        session_manager: Arc::new(TestSession("s1".into())),
        model_registry: Arc::new(TestModels),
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
        get_system_prompt_fn: Arc::new(String::new),
        get_system_prompt_options_fn: Arc::new(maho_ext_api::BuildSystemPromptOptions::default),
        registered_mcp_servers: Vec::new(),
        update_tool_hook_status: None,
        logger: None,
        idle_coordinator: None,
        defer_macrotask: None,
        compaction_signal: Default::default(),
    };

    let runtime = ExtensionRuntime::default();
    let actions = Arc::new(TestSessionActions {
        active: Mutex::new(vec!["omo_browser_bridge".into(), "dynamic_tool".into()]),
    });
    runtime.bind_session_actions(actions);

    let scoped_runtime = runtime.registration_scope();
    let mut api = ExtensionApi::new(
        LoadedExtension::new(
            "test-perm",
            project_dir.path().to_path_buf(),
            SourceInfo::default(),
        ),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        scoped_runtime.clone(),
    );
    PermissionSystem.register(&mut api);
    scoped_runtime.set_flag("permission-preset", FlagValue::String("ask".into()));

    let mut bb_def = ToolDefinition::new(
        "omo_browser_bridge",
        "Browser bridge",
        json!({"type": "object"}),
        Arc::new(|_| Box::pin(async { Ok(ToolResult::text("ok")) })),
    );
    bb_def.permission_parser = Some(Arc::new(|_input, _cwd| Vec::new()));
    api.try_register_tool(bb_def).expect("register bridge tool");

    let mut dynamic_def = ToolDefinition::new(
        "dynamic_tool",
        "Dynamic tool",
        json!({"type": "object"}),
        Arc::new(|_| Box::pin(async { Ok(ToolResult::text("ok")) })),
    );
    dynamic_def.permission_parser = Some(Arc::new(|input, _cwd| {
        if input.get("allow").and_then(serde_json::Value::as_bool) == Some(true) {
            Vec::new()
        } else {
            vec![ToolPermissionRequest::new(
                "dynamic_perm",
                vec!["item".into()],
                vec!["item/*".into()],
            )]
        }
    }));
    api.try_register_tool(dynamic_def)
        .expect("register dynamic tool");

    scoped_runtime
        .commit_registration()
        .expect("commit registration succeeds");

    let session_start_handlers = api.registered.handlers[&EventKind::SessionStart].clone();
    let mut start_event = ExtensionEvent::SessionStart(maho_ext_api::SessionStartEvent {
        sizes_only: false,
        reason: maho_ext_api::SessionReason::Startup,
        initial_model_provenance: None,
        previous_session_file: None,
        attended: None,
    });
    for h in session_start_handlers {
        h(&mut start_event, &ctx).await.expect("start ok");
    }

    let tool_call_handlers = api.registered.handlers[&EventKind::ToolCall].clone();

    let mut bb_call = ExtensionEvent::ToolCall(ToolCallEvent {
        tool_name: "omo_browser_bridge".into(),
        tool_call_id: "c1".into(),
        input: json!({"op": "state"}),
        parent_tool_call_id: None,
    });
    let bb_res = tool_call_handlers[0](&mut bb_call, &ctx)
        .await
        .expect("bb call ok");
    assert!(matches!(bb_res, EventResult::None));

    let mut dynamic_deny = ExtensionEvent::ToolCall(ToolCallEvent {
        tool_name: "dynamic_tool".into(),
        tool_call_id: "c2".into(),
        input: json!({"allow": false}),
        parent_tool_call_id: None,
    });
    let deny_res = tool_call_handlers[0](&mut dynamic_deny, &ctx)
        .await
        .expect("deny call ok");
    assert!(matches!(
        deny_res,
        EventResult::ToolCall(ToolCallEventResult {
            block: Some(true),
            ..
        })
    ));

    let mut dynamic_allow = ExtensionEvent::ToolCall(ToolCallEvent {
        tool_name: "dynamic_tool".into(),
        tool_call_id: "c3".into(),
        input: json!({"allow": true}),
        parent_tool_call_id: None,
    });
    let allow_res = tool_call_handlers[0](&mut dynamic_allow, &ctx)
        .await
        .expect("allow call ok");
    assert!(matches!(allow_res, EventResult::None));

    let mut unknown_call = ExtensionEvent::ToolCall(ToolCallEvent {
        tool_name: "unknown_tool".into(),
        tool_call_id: "c4".into(),
        input: json!({}),
        parent_tool_call_id: None,
    });
    let unknown_res = tool_call_handlers[0](&mut unknown_call, &ctx)
        .await
        .expect("unknown call ok");
    assert!(matches!(
        unknown_res,
        EventResult::ToolCall(ToolCallEventResult {
            block: Some(true),
            ..
        })
    ));

    // Reload: re-register dynamic_tool with parser that now returns empty requests (allow) even when allow: false
    let mut reload_def = ToolDefinition::new(
        "dynamic_tool",
        "Dynamic tool reloaded",
        json!({"type": "object"}),
        Arc::new(|_| Box::pin(async { Ok(ToolResult::text("ok")) })),
    );
    reload_def.permission_parser = Some(Arc::new(|_input, _cwd| Vec::new()));
    api.try_register_tool(reload_def)
        .expect("re-register dynamic tool");

    let mut reloaded_call = ExtensionEvent::ToolCall(ToolCallEvent {
        tool_name: "dynamic_tool".into(),
        tool_call_id: "c5".into(),
        input: json!({"allow": false}),
        parent_tool_call_id: None,
    });
    let reloaded_res = tool_call_handlers[0](&mut reloaded_call, &ctx)
        .await
        .expect("reloaded call ok");
    assert!(matches!(reloaded_res, EventResult::None));
}

/// Registers the permission extension with `flags` and runs its `session_start` in a TUI
/// context whose notifications the returned UI records.
async fn start_with_flags(
    project: &std::path::Path,
    flags: &[(&str, &str)],
) -> (ExtensionApi, Arc<TestUi>, ExtensionContext) {
    let ui = Arc::new(TestUi::default());
    let session = Arc::new(TestSession(project.display().to_string()));
    let ctx = context_with_ui(ui.clone(), session, project);
    start_in(ctx, ui, flags).await
}

/// [`start_with_flags`] in a given context, whose notifications `ui` records.
async fn start_in(
    ctx: ExtensionContext,
    ui: Arc<TestUi>,
    flags: &[(&str, &str)],
) -> (ExtensionApi, Arc<TestUi>, ExtensionContext) {
    let project = ctx.cwd.clone();
    let project = project.as_path();
    let runtime = ExtensionRuntime::default();
    let actions = Arc::new(TestSessionActions {
        active: Mutex::new(vec!["bash".into(), "read".into()]),
    });
    runtime.bind_session_actions(actions);
    let scoped = runtime.registration_scope();
    let mut api = ExtensionApi::new(
        LoadedExtension::new("permission", project.to_path_buf(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        scoped.clone(),
    );
    PermissionSystem.register(&mut api);
    for (name, value) in flags {
        scoped.set_flag(name, FlagValue::String((*value).into()));
    }
    scoped.commit_registration().expect("commit registration");
    let mut start = ExtensionEvent::SessionStart(maho_ext_api::SessionStartEvent {
        sizes_only: false,
        reason: maho_ext_api::SessionReason::Startup,
        initial_model_provenance: None,
        previous_session_file: None,
        attended: None,
    });
    for handler in api.registered.handlers[&EventKind::SessionStart].clone() {
        handler(&mut start, &ctx).await.expect("session_start");
    }
    (api, ui, ctx)
}

/// Runs the extension's `tool_call` hook for one call.
async fn tool_call(
    api: &ExtensionApi,
    ctx: &ExtensionContext,
    tool: &str,
    input: JsonValue,
) -> EventResult {
    let mut event = ExtensionEvent::ToolCall(ToolCallEvent {
        tool_name: tool.into(),
        tool_call_id: format!("{tool}-call"),
        input,
        parent_tool_call_id: None,
    });
    let handler = &api.registered.handlers[&EventKind::ToolCall][0];
    handler(&mut event, ctx).await.expect("tool_call")
}

/// Why the `tool_call` hook blocks a call, or `None` when the call may run.
fn block_reason(result: EventResult) -> Option<String> {
    match result {
        EventResult::ToolCall(ToolCallEventResult {
            block: Some(true),
            reason,
            ..
        }) => Some(reason.unwrap_or_default()),
        _ => None,
    }
}

#[tokio::test]
async fn session_start_reports_each_dropped_permission_entry_and_keeps_the_valid_ones() {
    let project = tempfile::tempdir().expect("project");
    // Given the default `full-access` and one valid deny entry between two malformed ones.
    let flag = "bash=deny,edit=denied,read";
    let (api, ui, ctx) = start_with_flags(project.path(), &[("permission", flag)]).await;
    // Then session_start reported each dropped entry once, as a warning.
    let expected: Vec<_> = parse_permission_flag_entries(flag)
        .dropped
        .iter()
        .map(|entry| (entry.to_string(), NotificationType::Warning))
        .collect();
    assert_eq!(expected.len(), 2);
    assert_eq!(ui.notices(), expected);
    // And the valid entry still applies: only that rule overrides `full-access` for bash.
    let result = tool_call(&api, &ctx, "bash", json!({"command": "ls"})).await;
    assert!(block_reason(result).is_some(), "bash=deny is applied");
}

#[tokio::test]
async fn an_unknown_permission_preset_is_reported_and_refuses_every_call() {
    let project = tempfile::tempdir().expect("project");
    // Given a preset name that names no preset (`read-only` does).
    let flags = [("permission-preset", "readonly")];
    let (api, ui, ctx) = start_with_flags(project.path(), &flags).await;
    // Then session_start reported the failure once, as an error naming the value.
    let notices = ui.notices();
    assert_eq!(notices.len(), 1, "{notices:?}");
    let (text, kind) = &notices[0];
    assert_eq!(*kind, NotificationType::Error);
    assert!(text.contains("readonly"), "{text}");
    // And no call runs unchecked: before the fix the policy stayed unloaded and this read ran.
    let result = tool_call(&api, &ctx, "read", json!({"path": "notes.txt"})).await;
    let reason = block_reason(result).expect("the read is refused");
    assert!(reason.contains("readonly"), "{reason}");
}

#[tokio::test]
async fn a_settings_file_that_does_not_parse_refuses_every_call() {
    let project = tempfile::tempdir().expect("project");
    // Given a settings file whose deny rule sits in JSON that does not parse (senpi#6556).
    let settings_dir = project.path().join(".omo");
    std::fs::create_dir_all(&settings_dir).expect("settings dir");
    std::fs::write(
        settings_dir.join("settings.json"),
        r#"{"permission": {"bash": "deny"},,}"#,
    )
    .expect("settings file");
    let (api, ui, ctx) = start_with_flags(project.path(), &[]).await;
    // Then session_start reported the failure as an error naming the file.
    let notices = ui.notices();
    assert_eq!(notices.len(), 1, "{notices:?}");
    let (text, kind) = &notices[0];
    assert_eq!(*kind, NotificationType::Error);
    assert!(text.contains("settings.json"), "{text}");
    // And no call runs: before the fix the file read as empty and the default full-access allowed this read.
    let result = tool_call(&api, &ctx, "read", json!({"path": "notes.txt"})).await;
    let reason = block_reason(result).expect("the read is refused");
    assert!(reason.contains("settings.json"), "{reason}");
}

#[tokio::test]
async fn an_untrusted_projects_deny_applies_and_its_ignored_allow_is_reported() {
    let project = tempfile::tempdir().expect("project");
    let agent = tempfile::tempdir().expect("agent dir");
    // Given an untrusted project whose own settings deny bash and allow webfetch.
    let settings_dir = project.path().join(maho_core::config::config_dir_name());
    std::fs::create_dir_all(&settings_dir).expect("settings dir");
    std::fs::write(
        settings_dir.join("settings.json"),
        r#"{"permission": {"bash": "deny", "webfetch": "allow"}}"#,
    )
    .expect("settings file");
    let ui = Arc::new(TestUi::default());
    let session = Arc::new(TestSession(project.path().display().to_string()));
    let mut ctx = context_with_ui(ui.clone(), session, project.path());
    // The person's own settings live apart from the project's.
    ctx.agent_dir = agent.path().to_path_buf();
    ctx.is_project_trusted_fn = Arc::new(|| false);
    let (api, ui, ctx) = start_in(ctx, ui, &[]).await;
    // Then the ignored allow rule is reported as a warning naming it.
    let notices = ui.notices();
    assert_eq!(notices.len(), 1, "{notices:?}");
    let (text, kind) = &notices[0];
    assert_eq!(*kind, NotificationType::Warning);
    assert!(text.contains("webfetch"), "{text}");
    // And the project's deny still refuses bash: before the fix an untrusted project's file was not read at all.
    let result = tool_call(&api, &ctx, "bash", json!({"command": "ls"})).await;
    assert!(
        block_reason(result).is_some(),
        "the project's bash deny applies"
    );
}

/// The configured shell decides how a command is read: cmd.exe runs `del` where bash prints it.
#[tokio::test]
async fn a_remembered_command_is_asked_again_when_the_shell_is_cmd() {
    for (shell, approved) in [("bash", true), ("cmd.exe", false), ("pwsh.exe", false)] {
        let project = tempfile::tempdir().expect("project");
        let shell_path = project.path().join(shell);
        std::fs::write(&shell_path, "").expect("shell");
        let settings_dir = project.path().join(maho_core::config::config_dir_name());
        std::fs::create_dir_all(&settings_dir).expect("settings dir");
        std::fs::write(
            settings_dir.join("settings.json"),
            json!({ "shellPath": shell_path }).to_string(),
        )
        .expect("settings file");
        let flags = [("permission", "bash=ask,bash:echo *=allow")];
        let (api, _ui, ctx) = start_with_flags(project.path(), &flags).await;
        let input = json!({ "command": "echo '& del x &'" });
        let blocked = block_reason(tool_call(&api, &ctx, "bash", input).await);
        assert_eq!(blocked.is_none(), approved, "{shell}: {blocked:?}");
    }
}

/// The hook passes the opened path on, so the rule holds for a spelling it does not name.
#[tokio::test]
async fn a_denied_folder_is_refused_in_another_spelling_through_the_tool_call_hook() {
    let project = tempfile::tempdir().expect("project");
    let flags = [("permission", "read:secret/*=deny")];
    let (api, _ui, ctx) = start_with_flags(project.path(), &flags).await;
    for (path, refused) in [("./secret/key", true), ("./docs/guide", false)] {
        let result = tool_call(&api, &ctx, "read", json!({ "path": path })).await;
        assert_eq!(block_reason(result).is_some(), refused, "{path}");
    }
}

/// The terminal tools ignore an untrusted project's `shellPath`, so its commands are still read as bash.
#[cfg(unix)]
#[tokio::test]
async fn an_untrusted_projects_shell_does_not_change_how_a_command_is_read() {
    let project = tempfile::tempdir().expect("project");
    let agent = tempfile::tempdir().expect("agent dir");
    let shell_path = project.path().join("cmd.exe");
    std::fs::write(&shell_path, "").expect("shell");
    let settings_dir = project.path().join(maho_core::config::config_dir_name());
    std::fs::create_dir_all(&settings_dir).expect("settings dir");
    std::fs::write(
        settings_dir.join("settings.json"),
        json!({ "shellPath": shell_path }).to_string(),
    )
    .expect("settings file");
    let ui = Arc::new(TestUi::default());
    let session = Arc::new(TestSession(project.path().display().to_string()));
    let mut ctx = context_with_ui(ui.clone(), session, project.path());
    ctx.agent_dir = agent.path().to_path_buf();
    ctx.is_project_trusted_fn = Arc::new(|| false);
    let flags = [("permission", "bash=ask,bash:echo *=allow")];
    let (api, _ui, ctx) = start_in(ctx, ui, &flags).await;
    let result = tool_call(&api, &ctx, "bash", json!({ "command": "echo hi" })).await;
    assert_eq!(block_reason(result), None);
}
