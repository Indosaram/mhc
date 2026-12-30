use maho_ext_api::*;
use maho_ext_host::*;
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Mutex},
};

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
        Box::pin(async { Ok(None) })
    }
}
struct TestUi;
impl ExtensionUi for TestUi {
    fn factories(&self) -> Option<&dyn ExtensionUiFactories> {
        Some(self)
    }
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
impl ExtensionUiFactories for TestUi {
    fn set_widget_factory(
        &self,
        _: &str,
        _: Option<TuiComponentFactory>,
        _: ExtensionWidgetOptions,
    ) {
    }
    fn set_header_factory(&self, _: Option<TuiComponentFactory>) {}
    fn set_footer_factory(&self, _: Option<FooterComponentFactory>) {}
    fn custom_factory(
        &self,
        _: CustomComponentFactory,
        _: CustomUiFactoryOptions,
    ) -> ExtensionFuture<'_, JsonValue> {
        Box::pin(async { Err("UI not available".into()) })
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

#[tokio::test]
async fn lifecycle_ui_emits_prompt_pair_and_rejects_stale_prompts() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = events.clone();
    let runtime = ExtensionRuntime::default();
    let ui = maho_ext_host::ui::LifecycleUi::new(
        Arc::new(TestUi),
        runtime.clone(),
        Arc::new(move |event| {
            observed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(event)
        }),
    );
    assert!(
        !ui.confirm("Confirm", "message", ExtensionUiDialogOptions::default())
            .await
    );
    {
        let events = events.lock().unwrap();
        assert!(
            matches!(&events[0], ExtensionEvent::UiPromptStart { kind: UiPromptKind::Confirm, title: Some(title) } if title == "Confirm")
        );
        assert!(
            matches!(&events[1], ExtensionEvent::UiPromptEnd { kind: UiPromptKind::Confirm, title: Some(title) } if title == "Confirm")
        );
    }
    runtime.invalidate("reloaded");
    assert_eq!(
        ExtensionUi::editor(&ui, "late", None)
            .await
            .unwrap_err()
            .message,
        "reloaded"
    );
}

#[tokio::test]
async fn lifecycle_ui_emits_prompt_pair_for_ephemeral_dialogs() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = events.clone();
    let ui = maho_ext_host::ui::LifecycleUi::new(
        Arc::new(TestUi),
        ExtensionRuntime::default(),
        Arc::new(move |event| {
            observed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(event)
        }),
    );
    let dialog = || ExtensionUiDialogOptions {
        ephemeral: true,
        ..Default::default()
    };
    assert!(!ui.confirm("Confirm", "message", dialog()).await);
    let _ = ui.select("Select", &["a".to_owned()], dialog()).await;
    let _ = ui.input("Input", None, dialog()).await;
    let events = events.lock().unwrap();
    assert_eq!(events.len(), 6);
    for (pair, expected) in events.chunks(2).zip([
        (UiPromptKind::Confirm, "Confirm"),
        (UiPromptKind::Select, "Select"),
        (UiPromptKind::Input, "Input"),
    ]) {
        assert!(
            matches!(&pair[0], ExtensionEvent::UiPromptStart { kind, title: Some(title) } if *kind == expected.0 && title == expected.1)
        );
        assert!(
            matches!(&pair[1], ExtensionEvent::UiPromptEnd { kind, title: Some(title) } if *kind == expected.0 && title == expected.1)
        );
    }
}

/// Records every fire-and-forget update that reaches the bound UI.
#[derive(Default)]
struct UpdateCountingUi(Mutex<Vec<&'static str>>);
impl UpdateCountingUi {
    fn record(&self, update: &'static str) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(update);
    }
    fn updates(&self) -> Vec<&'static str> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}
impl ExtensionUi for UpdateCountingUi {
    fn factories(&self) -> Option<&dyn ExtensionUiFactories> {
        Some(self)
    }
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
    fn notify(&self, _: &str, _: NotificationType) {
        self.record("notify");
    }
    fn set_status(&self, _: &str, _: Option<&str>) {
        self.record("set_status");
    }
    fn set_widget(&self, _: &str, _: Option<WidgetContent>, _: ExtensionWidgetOptions) {
        self.record("set_widget");
    }
    fn set_header(&self, _: Option<ComponentFactory>) {}
    fn set_footer(&self, _: Option<ComponentFactory>) {}
    fn set_title(&self, _: &str) {
        self.record("set_title");
    }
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
impl ExtensionUiFactories for UpdateCountingUi {
    fn set_widget_factory(
        &self,
        _: &str,
        _: Option<TuiComponentFactory>,
        _: ExtensionWidgetOptions,
    ) {
    }
    fn set_header_factory(&self, _: Option<TuiComponentFactory>) {
        self.record("set_header_factory");
    }
    fn set_footer_factory(&self, _: Option<FooterComponentFactory>) {}
    fn custom_factory(
        &self,
        _: CustomComponentFactory,
        _: CustomUiFactoryOptions,
    ) -> ExtensionFuture<'_, JsonValue> {
        Box::pin(async { Err("UI not available".into()) })
    }
}

// A factory interface retained past retirement cannot reach the bound UI; the stale update is
// dropped rather than raised as a panic.
#[test]
fn retained_ui_factory_interface_cannot_bypass_stale_guard() {
    let inner = Arc::new(UpdateCountingUi::default());
    let runtime = ExtensionRuntime::default();
    let ui = maho_ext_host::ui::LifecycleUi::new(inner.clone(), runtime.clone(), Arc::new(|_| {}));
    let factories = ui.factories().unwrap();
    factories.set_header_factory(None);
    runtime.invalidate("replaced");
    factories.set_header_factory(None);
    assert_eq!(inner.updates(), ["set_header_factory"]);
}

// Fire-and-forget updates reach the bound UI while live and are dropped once the runtime retires.
#[test]
fn lifecycle_ui_drops_fire_and_forget_updates_after_runtime_retires() {
    let inner = Arc::new(UpdateCountingUi::default());
    let runtime = ExtensionRuntime::default();
    let ui = maho_ext_host::ui::LifecycleUi::new(inner.clone(), runtime.clone(), Arc::new(|_| {}));
    let publish = |ui: &maho_ext_host::ui::LifecycleUi| {
        ui.notify("message", NotificationType::Info);
        ui.set_status("memory", Some("ok"));
        ui.set_widget("widget", None, ExtensionWidgetOptions::default());
        ui.set_title("title");
    };
    publish(&ui);
    let live = ["notify", "set_status", "set_widget", "set_title"];
    assert_eq!(inner.updates(), live);
    runtime.invalidate("replaced");
    publish(&ui);
    assert_eq!(inner.updates(), live);
}

// The reported crash: a background blocking task publishing a footer status after session
// replacement. The task must finish normally instead of unwinding with the stale failure.
#[tokio::test]
async fn stale_status_from_blocking_task_completes_without_panic() {
    let inner = Arc::new(UpdateCountingUi::default());
    let runtime = ExtensionRuntime::default();
    let ui: Arc<dyn ExtensionUi> = Arc::new(maho_ext_host::ui::LifecycleUi::new(
        inner.clone(),
        runtime.clone(),
        Arc::new(|_| {}),
    ));
    runtime.invalidate("replaced");
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio::task::spawn_blocking(move || ui.set_status("memory", Some("dirty"))),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(inner.updates().is_empty());
}

// Requests and getters still report the stale context to their caller.
#[tokio::test]
async fn lifecycle_ui_requests_and_getters_still_report_stale_context() {
    let runtime = ExtensionRuntime::default();
    let ui =
        maho_ext_host::ui::LifecycleUi::new(Arc::new(TestUi), runtime.clone(), Arc::new(|_| {}));
    runtime.invalidate("replaced");
    assert_eq!(
        ExtensionUi::editor(&ui, "late", None)
            .await
            .unwrap_err()
            .message,
        "replaced"
    );
    let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ui.get_editor_text()))
        .unwrap_err();
    assert_eq!(
        failure.downcast_ref::<ExtensionFailure>().unwrap().message,
        "replaced"
    );
}

#[test]
fn lifecycle_ui_set_subagent_cost_on_invalidated_runtime_does_not_panic() {
    let runtime = ExtensionRuntime::default();
    let ui =
        maho_ext_host::ui::LifecycleUi::new(Arc::new(TestUi), runtime.clone(), Arc::new(|_| {}));
    runtime.invalidate("stale");
    assert!(!ui.supports_subagent_cost());
    maho_ext_api::ExtensionUi::set_subagent_cost(&ui, Some(0.5));
}

#[tokio::test]
async fn completed_dialog_rejects_runtime_invalidated_after_prompt_start() {
    let runtime = ExtensionRuntime::default();
    let captured = runtime.clone();
    let ui = maho_ext_host::ui::LifecycleUi::new(
        Arc::new(TestUi),
        runtime,
        Arc::new(move |event| {
            if matches!(event, ExtensionEvent::UiPromptStart { .. }) {
                captured.invalidate("replaced during dialog");
            }
        }),
    );
    let result =
        tokio::spawn(async move { ui.confirm("confirm", "message", Default::default()).await })
            .await;
    let panic = result.unwrap_err().into_panic();
    assert_eq!(
        panic.downcast_ref::<ExtensionFailure>().unwrap().message,
        "replaced during dialog"
    );
}
struct RenderCountingUi(std::sync::atomic::AtomicUsize);
impl ExtensionUi for RenderCountingUi {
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
    fn request_render(&self) -> Result<(), ExtensionFailure> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
    fn set_side_column(&self, _: Option<ExtensionSideColumn>) -> Result<(), ExtensionFailure> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}
// A repaint requested through the lifecycle wrapper reaches the bound UI; a stale runtime rejects it.
#[test]
fn lifecycle_ui_forwards_request_render_while_active() {
    let inner = Arc::new(RenderCountingUi(Default::default()));
    let runtime = ExtensionRuntime::default();
    let ui = maho_ext_host::ui::LifecycleUi::new(inner.clone(), runtime.clone(), Arc::new(|_| {}));
    ui.request_render().unwrap();
    assert_eq!(inner.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    runtime.invalidate("replaced");
    assert_eq!(ui.request_render().unwrap_err().message, "replaced");
    assert_eq!(inner.0.load(std::sync::atomic::Ordering::SeqCst), 1);
}
// Without the forward the side panel mounts nowhere, and only a debug line says so.
#[test]
fn lifecycle_ui_forwards_the_side_column_while_active() {
    let inner = Arc::new(RenderCountingUi(Default::default()));
    let runtime = ExtensionRuntime::default();
    let ui = maho_ext_host::ui::LifecycleUi::new(inner.clone(), runtime.clone(), Arc::new(|_| {}));
    ui.set_side_column(None).unwrap();
    assert_eq!(inner.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    runtime.invalidate("replaced");
    assert_eq!(ui.set_side_column(None).unwrap_err().message, "replaced");
    assert_eq!(inner.0.load(std::sync::atomic::Ordering::SeqCst), 1);
}
fn extension(path: &str, kind: EventKind, handler: ExtensionHandler) -> LoadedExtension {
    let mut ext = LoadedExtension::new(
        path,
        "/tmp".into(),
        SourceInfo {
            path: path.into(),
            source: "inline".into(),
            ..Default::default()
        },
    );
    ext.handlers.insert(kind, vec![handler]);
    ext
}
#[test]
fn new_runtime_event_names_round_trip() {
    for (kind, name) in [
        (EventKind::ProviderStreamEvent, "provider_stream_event"),
        (EventKind::AgentBeforeSettle, "agent_before_settle"),
        (EventKind::SessionControlWake, "session_control_wake"),
        (EventKind::ToolActivated, "tool_activated"),
    ] {
        assert_eq!(EventKind::parse(name), Some(kind));
        assert!(EventKind::ALL.contains(&kind));
    }
}
#[test]
fn preview_unsafe_handlers_are_reported_by_extension_path() {
    let mut safe = extension("safe", EventKind::BeforeAgentStart, none());
    safe.handler_options.insert(
        EventKind::BeforeAgentStart,
        vec![ExtensionHandlerOptions {
            preview_safe: true,
            mutates_messages: None,
            ..Default::default()
        }],
    );
    let unsafe_ext = extension("unsafe", EventKind::BeforeAgentStart, none());
    assert_eq!(
        runner(vec![safe, unsafe_ext]).preview_unsafe_before_agent_start_paths(),
        vec!["unsafe"]
    );
}
fn runner(extensions: Vec<LoadedExtension>) -> ExtensionRunner {
    ExtensionRunner::new(
        extensions,
        ExtensionRuntime::default(),
        EventBus::default(),
        context(),
    )
}
fn before() -> BeforeAgentStartEvent {
    BeforeAgentStartEvent {
        prompt: "hello".into(),
        trigger: "prompt".into(),
        preview: false,
        images: None,
        system_prompt: "base".into(),
        system_prompt_options: BuildSystemPromptOptions::default(),
    }
}
fn input() -> InputEvent {
    InputEvent {
        input_id: "id".into(),
        text: "X".into(),
        images: None,
        source: InputSource::Interactive,
        streaming_behavior: None,
    }
}
fn result_event() -> ToolResultEvent {
    ToolResultEvent {
        tool_name: "bash".into(),
        tool_call_id: "call".into(),
        input: JsonValue::Null,
        content: vec![ToolContent::text("base")],
        details: None,
        is_error: false,
        usage: None,
    }
}
fn none() -> ExtensionHandler {
    Arc::new(|_, _| Box::pin(async { Ok(EventResult::None) }))
}
fn failure() -> ExtensionHandler {
    Arc::new(|_, _| {
        Box::pin(async {
            Err(ExtensionFailure {
                message: "boom".into(),
                stack: Some("test-stack".into()),
                class: None,
                code: None,
                abort_reason: None,
            })
        })
    })
}
fn transform(suffix: &'static str) -> ExtensionHandler {
    Arc::new(move |event, _| {
        Box::pin(async move {
            if let ExtensionEvent::Input(input) = event {
                return Ok(EventResult::Input(InputEventResult::Transform {
                    text: format!("{}{suffix}", input.text),
                    images: None,
                }));
            }
            Err("wrong event".into())
        })
    })
}
fn prompt(suffix: &'static str) -> ExtensionHandler {
    Arc::new(move |event, ctx| {
        Box::pin(async move {
            let ExtensionEvent::BeforeAgentStart(event) = event else {
                return Err("wrong event".into());
            };
            assert_eq!(ctx.get_system_prompt(), event.system_prompt);
            Ok(EventResult::BeforeAgentStart(BeforeAgentStartEventResult {
                system_prompt_parts: None,
                system_prompt: Some(format!("{}{suffix}", event.system_prompt)),
                message: None,
            }))
        })
    })
}

#[tokio::test]
async fn before_agent_start_preserves_turn_source_across_prompt_rewrites() {
    for trigger in ["prompt", "extension", "delivery"] {
        let observed = Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = observed.clone();
        let observer: ExtensionHandler = Arc::new(move |event, _| {
            let ExtensionEvent::BeforeAgentStart(event) = event else {
                panic!("before agent start");
            };
            captured
                .lock()
                .unwrap()
                .push((event.trigger.clone(), event.preview));
            Box::pin(async { Ok(EventResult::None) })
        });
        let mut runner = runner(vec![
            extension("rewrite", EventKind::BeforeAgentStart, prompt(" updated")),
            extension("observe", EventKind::BeforeAgentStart, observer),
        ]);
        let event = BeforeAgentStartEvent {
            trigger: trigger.into(),
            ..before()
        };
        let merged = runner
            .emit_before_agent_start(event)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(merged.system_prompt.as_deref(), Some("base updated"));
        assert_eq!(*observed.lock().unwrap(), [(trigger.to_owned(), false)]);
    }
}

#[tokio::test]
async fn before_agent_start_chains_in_senpi_order() {
    let mut runner = runner(vec![
        extension("first", EventKind::BeforeAgentStart, prompt("\nfirst")),
        extension("second", EventKind::BeforeAgentStart, prompt("\nsecond")),
    ]);
    let merged = runner
        .emit_before_agent_start(before())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(merged.system_prompt.as_deref(), Some("base\nfirst\nsecond"));
    assert!(merged.messages.is_empty());
    println!(
        "systemPrompt={:?}; handlers=first,second; errors={}",
        merged.system_prompt,
        runner.errors.len()
    );
}
#[tokio::test]
async fn before_agent_start_routes_before_prompt_messages_separately() {
    fn message(
        custom_type: &'static str,
        placement: Option<BeforeAgentStartPlacement>,
    ) -> ExtensionHandler {
        Arc::new(move |_, _| {
            Box::pin(async move {
                let result = BeforeAgentStartEventResult {
                    system_prompt_parts: None,
                    system_prompt: None,
                    message: Some(CustomMessage {
                        custom_type: custom_type.into(),
                        content: vec![ToolContent::text(custom_type)],
                        display: false,
                        details: None,
                    }),
                };
                Ok(match placement {
                    Some(placement) => EventResult::BeforeAgentStartPlaced(result, placement),
                    None => EventResult::BeforeAgentStart(result),
                })
            })
        })
    }
    let mut runner = runner(vec![
        extension(
            "placed",
            EventKind::BeforeAgentStart,
            message("A", Some(BeforeAgentStartPlacement::BeforePrompt)),
        ),
        extension("appended", EventKind::BeforeAgentStart, message("B", None)),
    ]);
    let merged = runner
        .emit_before_agent_start(before())
        .await
        .unwrap()
        .unwrap();
    let types = |messages: &[CustomMessage]| {
        messages
            .iter()
            .map(|message| message.custom_type.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(types(&merged.before_prompt_messages), ["A"]);
    assert_eq!(types(&merged.messages), ["B"]);
}

#[tokio::test]
async fn failing_handler_is_isolated_and_reported() {
    let mut runner = runner(vec![
        extension("/ext/failing", EventKind::BeforeAgentStart, failure()),
        extension("good", EventKind::BeforeAgentStart, prompt("\ngood")),
    ]);
    let merged = runner
        .emit_before_agent_start(before())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(merged.system_prompt.as_deref(), Some("base\ngood"));
    assert_eq!(runner.errors.len(), 1);
    assert_eq!(runner.errors[0].event, "before_agent_start");
    assert_eq!(runner.errors[0].stack.as_deref(), Some("test-stack"));
    println!(
        "{}; later handler=good; systemPrompt={:?}",
        format_extension_error_headline(&runner.errors[0]),
        merged.system_prompt
    );
}
#[tokio::test]
async fn stale_context_panic_is_reported_as_handler_error() {
    let stale: ExtensionHandler = Arc::new(|_, _| {
        Box::pin(async { std::panic::panic_any(ExtensionFailure::new("stale ctx")) })
    });
    let mut runner = runner(vec![
        extension("/ext/stale", EventKind::BeforeAgentStart, stale),
        extension("good", EventKind::BeforeAgentStart, prompt("\ngood")),
    ]);
    let merged = runner
        .emit_before_agent_start(before())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(merged.system_prompt.as_deref(), Some("base\ngood"));
    assert_eq!(runner.errors.len(), 1);
    assert_eq!(runner.errors[0].error, "stale ctx");
}
#[tokio::test]
async fn non_extension_failure_panic_still_unwinds() {
    let broken: ExtensionHandler = Arc::new(|_, _| Box::pin(async { panic!("bug") }));
    let mut runner = runner(vec![extension(
        "/ext/broken",
        EventKind::BeforeAgentStart,
        broken,
    )]);
    let result =
        tokio::spawn(async move { runner.emit_before_agent_start(before()).await.map(|_| ()) })
            .await;
    assert!(result.unwrap_err().is_panic());
}
#[tokio::test]
async fn before_agent_start_no_changes_returns_none() {
    assert!(
        runner(vec![extension(
            "empty",
            EventKind::BeforeAgentStart,
            none()
        )])
        .emit_before_agent_start(before())
        .await
        .unwrap()
        .is_none()
    );
}
#[tokio::test]
async fn before_agent_start_collects_messages_in_order() {
    let message = |name: &'static str| -> ExtensionHandler {
        Arc::new(move |_, _| {
            Box::pin(async move {
                Ok(EventResult::BeforeAgentStart(BeforeAgentStartEventResult {
                    system_prompt_parts: None,
                    message: Some(CustomMessage {
                        custom_type: name.into(),
                        content: vec![],
                        display: true,
                        details: None,
                    }),
                    system_prompt: None,
                }))
            })
        })
    };
    let mut runner = runner(vec![
        extension("a", EventKind::BeforeAgentStart, message("a")),
        extension("b", EventKind::BeforeAgentStart, message("b")),
    ]);
    assert_eq!(
        runner
            .emit_before_agent_start(before())
            .await
            .unwrap()
            .unwrap()
            .messages
            .iter()
            .map(|m| m.custom_type.as_str())
            .collect::<Vec<_>>(),
        vec!["a", "b"]
    );
}
#[tokio::test]
async fn multiple_handlers_per_extension_preserve_registration_order() {
    let mut ext = extension("one", EventKind::BeforeAgentStart, prompt("1"));
    ext.handlers
        .get_mut(&EventKind::BeforeAgentStart)
        .unwrap()
        .push(prompt("2"));
    assert_eq!(
        runner(vec![ext])
            .emit_before_agent_start(before())
            .await
            .unwrap()
            .unwrap()
            .system_prompt
            .as_deref(),
        Some("base12")
    );
}
#[tokio::test]
async fn late_runtime_registration_keeps_load_registered_handlers() {
    let runtime = ExtensionRuntime::default();
    let mut runner = ExtensionRunner::new(
        vec![extension(
            "omo",
            EventKind::BeforeAgentStart,
            prompt("\nmemory"),
        )],
        runtime.clone(),
        EventBus::default(),
        context(),
    );
    let mut late = ExtensionApi::new(
        LoadedExtension::new(
            "omo",
            "/tmp".into(),
            SourceInfo {
                path: "omo".into(),
                source: "inline".into(),
                ..Default::default()
            },
        ),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        runtime.clone(),
    );
    late.on(EventKind::BeforeAgentStart, prompt("\ntask"));

    let merged = runner
        .emit_before_agent_start(before())
        .await
        .unwrap()
        .unwrap();

    assert_eq!(merged.system_prompt.as_deref(), Some("base\nmemory\ntask"));
}
#[tokio::test]
async fn runtime_registration_that_repeats_load_handlers_dispatches_once() {
    let runtime = ExtensionRuntime::default();
    let memory: ExtensionHandler = prompt("\nmemory");
    let loaded = extension("omo", EventKind::BeforeAgentStart, memory.clone());
    let mut runner = ExtensionRunner::new(
        vec![loaded.clone()],
        runtime.clone(),
        EventBus::default(),
        context(),
    );
    let mut late = ExtensionApi::new(
        loaded,
        ExtensionSessionProfile::default(),
        EventBus::default(),
        runtime.clone(),
    );
    late.on(EventKind::BeforeAgentStart, prompt("\ntask"));

    let merged = runner
        .emit_before_agent_start(before())
        .await
        .unwrap()
        .unwrap();

    assert_eq!(
        merged.system_prompt.as_deref(),
        Some("base\nmemory\ntask"),
        "a live registration that repeats the load handler must not double-dispatch"
    );
}
#[tokio::test]
async fn input_no_handlers_returns_continue() {
    assert_eq!(
        runner(vec![]).emit_input(input()).await.unwrap(),
        InputEventResult::Continue
    );
}
#[tokio::test]
async fn input_undefined_return_continues() {
    assert_eq!(
        runner(vec![extension("a", EventKind::Input, none())])
            .emit_input(input())
            .await
            .unwrap(),
        InputEventResult::Continue
    );
}
#[tokio::test]
async fn input_explicit_continue_continues() {
    let handler: ExtensionHandler =
        Arc::new(|_, _| Box::pin(async { Ok(EventResult::Input(InputEventResult::Continue)) }));
    assert_eq!(
        runner(vec![extension("a", EventKind::Input, handler)])
            .emit_input(input())
            .await
            .unwrap(),
        InputEventResult::Continue
    );
}
#[tokio::test]
async fn input_transform_preserves_images_when_omitted() {
    let mut input = input();
    input.images = Some(vec![ImageContent {
        data: "orig".into(),
        mime_type: "image/png".into(),
    }]);
    let images = input.images.clone();
    assert_eq!(
        runner(vec![extension("a", EventKind::Input, transform("1"))])
            .emit_input(input)
            .await
            .unwrap(),
        InputEventResult::Transform {
            text: "X1".into(),
            images
        }
    );
}
#[tokio::test]
async fn input_transform_replaces_images_when_present() {
    let images = vec![ImageContent {
        data: "new".into(),
        mime_type: "image/jpeg".into(),
    }];
    let expected = images.clone();
    let handler: ExtensionHandler = Arc::new(move |_, _| {
        let images = images.clone();
        Box::pin(async move {
            Ok(EventResult::Input(InputEventResult::Transform {
                text: "new".into(),
                images: Some(images),
            }))
        })
    });
    assert_eq!(
        runner(vec![extension("a", EventKind::Input, handler)])
            .emit_input(input())
            .await
            .unwrap(),
        InputEventResult::Transform {
            text: "new".into(),
            images: Some(expected)
        }
    );
}
#[tokio::test]
async fn input_transforms_chain_across_extensions() {
    assert_eq!(
        runner(vec![
            extension("a", EventKind::Input, transform("[1]")),
            extension("b", EventKind::Input, transform("[2]"))
        ])
        .emit_input(input())
        .await
        .unwrap(),
        InputEventResult::Transform {
            text: "X[1][2]".into(),
            images: None
        }
    );
}
#[tokio::test]
async fn input_handled_short_circuits() {
    let handled: ExtensionHandler =
        Arc::new(|_, _| Box::pin(async { Ok(EventResult::Input(InputEventResult::Handled)) }));
    let never: ExtensionHandler =
        Arc::new(|_, _| Box::pin(async { panic!("subsequent handler ran") }));
    assert_eq!(
        runner(vec![
            extension("a", EventKind::Input, handled),
            extension("b", EventKind::Input, never)
        ])
        .emit_input(input())
        .await
        .unwrap(),
        InputEventResult::Handled
    );
}
#[tokio::test]
async fn input_passes_all_sources() {
    for source in [
        InputSource::Interactive,
        InputSource::Rpc,
        InputSource::Extension,
    ] {
        let handler: ExtensionHandler = Arc::new(move |event, _| {
            Box::pin(async move {
                let ExtensionEvent::Input(event) = event else {
                    panic!()
                };
                assert_eq!(event.source, source);
                Ok(EventResult::None)
            })
        });
        let mut input = input();
        input.source = source;
        runner(vec![extension("a", EventKind::Input, handler)])
            .emit_input(input)
            .await
            .unwrap();
    }
}
#[tokio::test]
async fn input_passes_streaming_behavior_and_id() {
    for behavior in [
        None,
        Some(StreamingBehavior::Steer),
        Some(StreamingBehavior::FollowUp),
    ] {
        let handler: ExtensionHandler = Arc::new(move |event, _| {
            Box::pin(async move {
                let ExtensionEvent::Input(event) = event else {
                    panic!()
                };
                assert_eq!(event.streaming_behavior, behavior);
                assert_eq!(event.input_id, "id");
                Ok(EventResult::None)
            })
        });
        let mut input = input();
        input.streaming_behavior = behavior;
        runner(vec![extension("a", EventKind::Input, handler)])
            .emit_input(input)
            .await
            .unwrap();
    }
}
#[tokio::test]
async fn input_error_continues_to_later_transform() {
    let mut runner = runner(vec![
        extension("bad", EventKind::Input, failure()),
        extension("good", EventKind::Input, transform("1")),
    ]);
    assert_eq!(
        runner.emit_input(input()).await.unwrap(),
        InputEventResult::Transform {
            text: "X1".into(),
            images: None
        }
    );
    assert_eq!(runner.errors[0].error, "boom");
}
#[test]
fn has_handlers_matches_each_registered_event() {
    for kind in EventKind::ALL {
        let runner = runner(vec![extension("a", kind, none())]);
        assert!(runner.has_handlers(kind));
    }
    assert!(!runner(vec![]).has_handlers(EventKind::Input));
}
#[tokio::test]
async fn generic_emit_isolates_errors_and_notifies_listeners() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let capture = Arc::clone(&seen);
    let mut runner = runner(vec![
        extension("bad", EventKind::AgentStart, failure()),
        extension("good", EventKind::AgentStart, none()),
    ]);
    runner.on_error(Arc::new(move |error| {
        capture.lock().unwrap().push(error.clone())
    }));
    runner.emit(ExtensionEvent::AgentStart).await.unwrap();
    assert_eq!(*seen.lock().unwrap(), runner.errors);
}
#[tokio::test]
async fn session_before_cancel_short_circuits() {
    let handler: ExtensionHandler = Arc::new(|_, _| {
        Box::pin(async {
            Ok(EventResult::SessionBefore(SessionBeforeEventResult {
                cancel: Some(true),
                reason: Some("busy".into()),
                ..Default::default()
            }))
        })
    });
    let mut runner = runner(vec![
        extension("a", EventKind::SessionBeforeReload, handler),
        extension("b", EventKind::SessionBeforeReload, failure()),
    ]);
    let EventResult::SessionBefore(result) = runner
        .emit(ExtensionEvent::SessionBeforeReload)
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(result.reason.as_deref(), Some("busy"));
    assert!(runner.errors.is_empty());
}
#[tokio::test]
async fn session_before_last_non_cancel_result_wins() {
    let handler = |reason: &'static str| -> ExtensionHandler {
        Arc::new(move |_, _| {
            Box::pin(async move {
                Ok(EventResult::SessionBefore(SessionBeforeEventResult {
                    reason: Some(reason.into()),
                    ..Default::default()
                }))
            })
        })
    };
    let EventResult::SessionBefore(result) = runner(vec![
        extension("a", EventKind::SessionBeforeReload, handler("a")),
        extension("b", EventKind::SessionBeforeReload, handler("b")),
    ])
    .emit(ExtensionEvent::SessionBeforeReload)
    .await
    .unwrap() else {
        panic!()
    };
    assert_eq!(result.reason.as_deref(), Some("b"));
}
#[tokio::test]
async fn tool_result_content_chains() {
    let handler = |text: &'static str| -> ExtensionHandler {
        Arc::new(move |event, _| {
            Box::pin(async move {
                let ExtensionEvent::ToolResult(event) = event else {
                    panic!()
                };
                let mut content = event.content.clone();
                content.push(ToolContent::text(text));
                Ok(EventResult::ToolResult(ToolResultEventResult {
                    content: Some(content),
                    ..Default::default()
                }))
            })
        })
    };
    let result = runner(vec![
        extension("a", EventKind::ToolResult, handler("a")),
        extension("b", EventKind::ToolResult, handler("b")),
    ])
    .emit_tool_result(result_event())
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        result.content,
        Some(vec![
            ToolContent::text("base"),
            ToolContent::text("a"),
            ToolContent::text("b")
        ])
    );
}
#[tokio::test]
async fn tool_result_partial_patches_preserve_prior_fields() {
    let first: ExtensionHandler = Arc::new(|_, _| {
        Box::pin(async {
            Ok(EventResult::ToolResult(ToolResultEventResult {
                content: Some(vec![ToolContent::text("first")]),
                details: Some(JsonValue::Bool(true)),
                ..Default::default()
            }))
        })
    });
    let second: ExtensionHandler = Arc::new(|_, _| {
        Box::pin(async {
            Ok(EventResult::ToolResult(ToolResultEventResult {
                is_error: Some(true),
                ..Default::default()
            }))
        })
    });
    let result = runner(vec![
        extension("a", EventKind::ToolResult, first),
        extension("b", EventKind::ToolResult, second),
    ])
    .emit_tool_result(result_event())
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result.content, Some(vec![ToolContent::text("first")]));
    assert_eq!(result.details, Some(JsonValue::Bool(true)));
    assert_eq!(result.is_error, Some(true));
}
#[tokio::test]
async fn tool_result_none_returns_none() {
    assert!(
        runner(vec![extension("a", EventKind::ToolResult, none())])
            .emit_tool_result(result_event())
            .await
            .unwrap()
            .is_none()
    );
}
#[tokio::test]
async fn tool_result_error_isolated_with_failed_hook_then_completed_hook() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let capture = Arc::clone(&events);
    let mut runner = runner(vec![
        extension("bad", EventKind::ToolResult, failure()),
        extension("good", EventKind::ToolResult, none()),
    ]);
    runner.set_tool_hook_lifecycle_observer(Some(Arc::new(move |event| {
        capture.lock().unwrap().push(event.clone())
    })));
    runner.emit_tool_result(result_event()).await.unwrap();
    let events = events.lock().unwrap();
    assert_eq!(events.len(), 4);
    assert!(matches!(
        events[1].phase,
        ToolHookPhase::End {
            status: ToolHookStatus::Failed,
            ..
        }
    ));
    assert!(matches!(
        events[3].phase,
        ToolHookPhase::End {
            status: ToolHookStatus::Completed,
            ..
        }
    ));
}
#[tokio::test]
async fn tool_call_mutations_chain_and_reach_caller() {
    let handler: ExtensionHandler = Arc::new(|event, _| {
        Box::pin(async move {
            let ExtensionEvent::ToolCall(event) = event else {
                panic!()
            };
            event.input = JsonValue::Bool(true);
            Ok(EventResult::None)
        })
    });
    let mut event = ToolCallEvent {
        tool_call_id: "call".into(),
        tool_name: "bash".into(),
        input: JsonValue::Null,
        parent_tool_call_id: None,
    };
    runner(vec![extension("a", EventKind::ToolCall, handler)])
        .emit_tool_call(&mut event)
        .await
        .unwrap();
    assert_eq!(event.input, JsonValue::Bool(true));
}
#[tokio::test]
async fn tool_call_block_short_circuits_and_reports_blocked_hook() {
    let handler: ExtensionHandler = Arc::new(|_, _| {
        Box::pin(async {
            Ok(EventResult::ToolCall(ToolCallEventResult {
                block: Some(true),
                reason: Some("no".into()),
                terminate: Some(true),
            }))
        })
    });
    let events = Arc::new(Mutex::new(Vec::new()));
    let capture = Arc::clone(&events);
    let mut runner = runner(vec![
        extension("a", EventKind::ToolCall, handler),
        extension("b", EventKind::ToolCall, failure()),
    ]);
    runner.set_tool_hook_lifecycle_observer(Some(Arc::new(move |e| {
        capture.lock().unwrap().push(e.clone())
    })));
    let mut event = ToolCallEvent {
        tool_call_id: "call".into(),
        tool_name: "bash".into(),
        input: JsonValue::Null,
        parent_tool_call_id: None,
    };
    assert_eq!(
        runner
            .emit_tool_call(&mut event)
            .await
            .unwrap()
            .unwrap()
            .terminate,
        Some(true)
    );
    assert!(matches!(
        events.lock().unwrap()[1].phase,
        ToolHookPhase::End {
            status: ToolHookStatus::Blocked,
            ..
        }
    ));
}
#[tokio::test]
async fn tool_call_errors_propagate_like_upstream() {
    let mut runner = runner(vec![extension("a", EventKind::ToolCall, failure())]);
    let mut event = ToolCallEvent {
        tool_call_id: "call".into(),
        tool_name: "bash".into(),
        input: JsonValue::Null,
        parent_tool_call_id: None,
    };
    assert_eq!(
        runner.emit_tool_call(&mut event).await.unwrap_err().message,
        "boom"
    );
    assert!(runner.errors.is_empty());
}
#[tokio::test]
async fn invalidating_tool_hook_does_not_publish_mutated_input() {
    let mut runner = runner(vec![]);
    let runtime = runner.runtime.clone();
    let handler: ExtensionHandler = Arc::new(move |event, _| {
        let runtime = runtime.clone();
        Box::pin(async move {
            let ExtensionEvent::ToolCall(event) = event else {
                panic!()
            };
            event.input = JsonValue::Bool(true);
            runtime.invalidate("replaced during tool hook");
            Ok(EventResult::None)
        })
    });
    Arc::make_mut(&mut runner.extensions).push(extension(
        "invalidate",
        EventKind::ToolCall,
        handler,
    ));
    let mut event = ToolCallEvent {
        tool_call_id: "call".into(),
        tool_name: "bash".into(),
        input: JsonValue::Null,
        parent_tool_call_id: None,
    };
    assert_eq!(
        runner.emit_tool_call(&mut event).await.unwrap_err().message,
        "replaced during tool hook"
    );
    assert_eq!(event.input, JsonValue::Null);
    assert_eq!(
        runner
            .emit_tool_result(result_event())
            .await
            .unwrap_err()
            .message,
        "replaced during tool hook"
    );
}
#[tokio::test]
async fn hook_updates_are_sanitized_bounded_and_stale_updates_ignored() {
    let updater = Arc::new(Mutex::new(None));
    let capture = Arc::clone(&updater);
    let handler: ExtensionHandler = Arc::new(move |_, ctx| {
        let capture = Arc::clone(&capture);
        Box::pin(async move {
            let update = ctx.update_tool_hook_status.clone().unwrap();
            update("line\u{1b}[31mone\ntwo\t\u{7} done");
            update(&"x".repeat(200));
            *capture.lock().unwrap() = Some(update);
            Ok(EventResult::None)
        })
    });
    let events = Arc::new(Mutex::new(Vec::new()));
    let captured_events = Arc::clone(&events);
    let mut runner = runner(vec![extension(
        "<builtin:hooks>",
        EventKind::ToolResult,
        handler,
    )]);
    runner.set_tool_hook_lifecycle_observer(Some(Arc::new(move |e| {
        captured_events.lock().unwrap().push(e.clone())
    })));
    runner.emit_tool_result(result_event()).await.unwrap();
    updater.lock().unwrap().as_ref().unwrap()("late");
    let events = events.lock().unwrap();
    assert_eq!(events.len(), 4);
    assert_eq!(events[1].status_message, "lineone two done");
    assert_eq!(events[2].status_message, format!("{}...", "x".repeat(76)));
    assert_eq!(events[3].status_message, events[2].status_message);
}
#[tokio::test]
async fn headers_mutate_in_place_and_ignore_return_value() {
    let handler: ExtensionHandler = Arc::new(|event, _| {
        Box::pin(async move {
            let ExtensionEvent::BeforeProviderHeaders { headers } = event else {
                panic!()
            };
            headers.insert("X-Turn".into(), Some("3".into()));
            Ok(EventResult::ProviderPayload(JsonValue::Null))
        })
    });
    let result = runner(vec![extension(
        "a",
        EventKind::BeforeProviderHeaders,
        handler,
    )])
    .emit_before_provider_headers(BTreeMap::from([("User-Agent".into(), Some("test".into()))]))
    .await
    .unwrap();
    assert_eq!(result.len(), 2);
    assert_eq!(result["X-Turn"].as_deref(), Some("3"));
}
#[tokio::test]
async fn headers_error_isolated_before_later_handler() {
    let handler: ExtensionHandler = Arc::new(|event, _| {
        Box::pin(async move {
            let ExtensionEvent::BeforeProviderHeaders { headers } = event else {
                panic!()
            };
            headers.insert("good".into(), Some("yes".into()));
            Ok(EventResult::None)
        })
    });
    let mut runner = runner(vec![
        extension("bad", EventKind::BeforeProviderHeaders, failure()),
        extension("good", EventKind::BeforeProviderHeaders, handler),
    ]);
    assert_eq!(
        runner
            .emit_before_provider_headers(BTreeMap::new())
            .await
            .unwrap()["good"]
            .as_deref(),
        Some("yes")
    );
    assert_eq!(runner.errors.len(), 1);
}
#[tokio::test]
async fn provider_payload_transform_chains_and_supports_null() {
    let first: ExtensionHandler = Arc::new(|_, _| {
        Box::pin(async { Ok(EventResult::ProviderPayload(JsonValue::Bool(true))) })
    });
    let second: ExtensionHandler = Arc::new(|event, _| {
        Box::pin(async move {
            let ExtensionEvent::BeforeProviderRequest { payload, .. } = event else {
                panic!()
            };
            assert_eq!(*payload, JsonValue::Bool(true));
            Ok(EventResult::ProviderPayload(JsonValue::Null))
        })
    });
    assert_eq!(
        runner(vec![
            extension("a", EventKind::BeforeProviderRequest, first),
            extension("b", EventKind::BeforeProviderRequest, second)
        ])
        .emit_before_provider_request(JsonValue::Bool(false), None)
        .await
        .unwrap(),
        JsonValue::Null
    );
}
#[tokio::test]
async fn provider_payload_excluded_extension_does_not_run() {
    assert_eq!(
        runner(vec![extension(
            "a",
            EventKind::BeforeProviderRequest,
            failure()
        )])
        .emit_before_provider_request(JsonValue::Null, Some("a"))
        .await
        .unwrap(),
        JsonValue::Null
    );
}
#[tokio::test]
async fn server_search_markers_reach_all_hooks_but_not_the_transport() {
    let handler: ExtensionHandler = Arc::new(|event, _| {
        Box::pin(async move {
            let ExtensionEvent::BeforeProviderRequest { payload, .. } = event else {
                panic!()
            };
            assert_eq!(payload["server_search_fallback"], true);
            assert_eq!(payload["__senpi_server_search_fallback"], true);
            Ok(EventResult::None)
        })
    });
    let result = runner(vec![
        extension("first", EventKind::BeforeProviderRequest, handler.clone()),
        extension("second", EventKind::BeforeProviderRequest, handler),
    ])
    .emit_before_provider_request(
        serde_json::json!({
            "server_search_fallback": true,
            "__senpi_server_search_fallback": true,
            "server_search_disabled": true,
            "__senpi_server_search_disabled": true,
            "tools": [{"type":"function", "name":"web_search"}],
        }),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        result,
        serde_json::json!({"tools":[{"type":"function", "name":"web_search"}]})
    );
}
#[tokio::test]
async fn context_clones_and_isolates_original_messages() {
    let handler: ExtensionHandler = Arc::new(|event, _| {
        Box::pin(async move {
            let ExtensionEvent::Context { messages, .. } = event else {
                panic!()
            };
            messages.clear();
            Ok(EventResult::None)
        })
    });
    let messages = vec![AgentMessage::Llm(Message::User(UserMessage {
        details: None,
        content: UserContent::Text("original".into()),
        timestamp: 1,
    }))];
    assert!(
        runner(vec![extension("a", EventKind::Context, handler)])
            .emit_context(&messages, ContextEntryIds::default(), None)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(messages.len(), 1);
}
fn user(text: &str) -> AgentMessage {
    AgentMessage::Llm(Message::User(UserMessage {
        details: None,
        content: UserContent::Text(text.into()),
        timestamp: 1,
    }))
}
fn context_with_mutation_option(
    handler: ExtensionHandler,
    mutates_messages: Option<bool>,
) -> LoadedExtension {
    let mut ext = extension("context", EventKind::Context, handler);
    ext.handler_options.insert(
        EventKind::Context,
        vec![ExtensionHandlerOptions {
            preview_safe: false,
            mutates_messages,
            ..Default::default()
        }],
    );
    ext
}
#[tokio::test]
async fn owned_context_readonly_declaration_reuses_allocation() {
    let handler: ExtensionHandler = Arc::new(|event, _| {
        Box::pin(async move {
            let ExtensionEvent::Context { messages, .. } = event else {
                panic!()
            };
            assert_eq!(messages.len(), 1);
            Ok(EventResult::None)
        })
    });
    let messages = vec![user("original")];
    let allocation = (messages.as_ptr(), messages.capacity());
    let result = runner(vec![context_with_mutation_option(handler, Some(false))])
        .emit_context_owned(messages, ContextEntryIds::default(), None)
        .await
        .unwrap();
    assert_eq!((result.as_ptr(), result.capacity()), allocation);
}
#[tokio::test]
async fn owned_context_mutating_declaration_preserves_fallback() {
    let runtime = ExtensionRuntime::default();
    let invalidate = runtime.clone();
    let handler: ExtensionHandler = Arc::new(move |event, _| {
        if let ExtensionEvent::Context { messages, .. } = event {
            messages.clear();
        }
        invalidate.invalidate("stale during dispatch");
        Box::pin(async { Ok(EventResult::None) })
    });
    let input = vec![user("original")];
    let expected = input.clone();
    let mut runner = ExtensionRunner::new(
        vec![context_with_mutation_option(handler, Some(true))],
        runtime,
        EventBus::default(),
        context(),
    );
    let result = runner
        .emit_context_owned(input, ContextEntryIds::default(), None)
        .await
        .unwrap_err();
    assert_eq!(result.messages, expected);
}
#[tokio::test]
async fn owned_context_missing_declaration_preserves_fallback() {
    let runtime = ExtensionRuntime::default();
    let invalidate = runtime.clone();
    let handler: ExtensionHandler = Arc::new(move |event, _| {
        if let ExtensionEvent::Context { messages, .. } = event {
            messages.clear();
        }
        invalidate.invalidate("stale during undeclared dispatch");
        Box::pin(async { Ok(EventResult::None) })
    });
    let input = vec![user("original")];
    let expected = input.clone();
    let mut runner = ExtensionRunner::new(
        vec![context_with_mutation_option(handler, None)],
        runtime,
        EventBus::default(),
        context(),
    );
    let result = runner
        .emit_context_owned(input, ContextEntryIds::default(), None)
        .await
        .unwrap_err();
    assert_eq!(result.messages, expected);
}
#[tokio::test]
async fn borrowed_context_entrypoint_keeps_readonly_input_isolated() {
    let handler: ExtensionHandler = Arc::new(|event, _| {
        Box::pin(async move {
            let ExtensionEvent::Context { messages, .. } = event else {
                panic!()
            };
            messages.clear();
            Ok(EventResult::None)
        })
    });
    let input = vec![user("original")];
    assert!(
        runner(vec![context_with_mutation_option(handler, Some(false))])
            .emit_context(&input, ContextEntryIds::default(), None)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(input, vec![user("original")]);
}
#[tokio::test]
async fn context_entry_ids_drop_for_replaced_messages() {
    let user = |text: &str| {
        AgentMessage::Llm(Message::User(UserMessage {
            details: None,
            content: UserContent::Text(text.into()),
            timestamp: 1,
        }))
    };
    let replace: ExtensionHandler = Arc::new(move |event, _| {
        let ExtensionEvent::Context { messages, .. } = event else {
            panic!()
        };
        let next = vec![
            AgentMessage::Llm(Message::User(UserMessage {
                details: None,
                content: UserContent::Text("changed".into()),
                timestamp: 1,
            })),
            messages[1].clone(),
        ];
        Box::pin(async move {
            Ok(EventResult::Context {
                messages: Some(next),
            })
        })
    });
    let seen = Arc::new(Mutex::new(Vec::new()));
    let captured = seen.clone();
    let observe: ExtensionHandler = Arc::new(move |event, _| {
        let ExtensionEvent::Context {
            messages,
            entry_ids,
            ..
        } = event
        else {
            panic!()
        };
        *captured.lock().unwrap() = entry_ids.get(messages).to_vec();
        Box::pin(async { Ok(EventResult::None) })
    });
    runner(vec![
        extension("a", EventKind::Context, replace),
        extension("b", EventKind::Context, observe),
    ])
    .emit_context(
        &[user("one"), user("two")],
        ContextEntryIds::new(vec![Some("e1".into()), Some("e2".into())]),
        None,
    )
    .await
    .unwrap();
    assert_eq!(*seen.lock().unwrap(), vec![None, Some("e2".to_owned())]);
}
/// The old dispatch stamped every message before the first handler and dropped a stamp at each
/// replacement whose message changed; a lazy source read after the replacements must agree.
#[tokio::test]
async fn lazy_context_entry_ids_match_eager_stamps_and_run_only_when_read() {
    let user = |text: &str, timestamp: i64| {
        AgentMessage::Llm(Message::User(UserMessage {
            details: None,
            content: UserContent::Text(text.into()),
            timestamp,
        }))
    };
    let original = vec![user("one", 1), user("two", 2), user("three", 3)];
    let stamps = vec![Some("e1".to_owned()), None, Some("e3".to_owned())];
    let steps = [
        vec![
            user("one", 1),
            user("two", 2),
            user("changed", 3),
            user("four", 4),
        ],
        vec![user("one", 1), user("two", 2), user("three", 3)],
    ];
    let mut eager = stamps.clone();
    let mut previous = original.clone();
    for next in &steps {
        eager = next
            .iter()
            .enumerate()
            .map(|(index, message)| {
                eager
                    .get(index)
                    .cloned()
                    .flatten()
                    .filter(|_| previous.get(index) == Some(message))
            })
            .collect();
        previous = next.clone();
    }
    assert_eq!(eager, [Some("e1".to_owned()), None, None]);
    let replacer = |next: Vec<AgentMessage>| -> ExtensionHandler {
        Arc::new(move |_, _| {
            let next = next.clone();
            Box::pin(async move {
                Ok(EventResult::Context {
                    messages: Some(next),
                })
            })
        })
    };
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let source = |calls: Arc<std::sync::atomic::AtomicUsize>| {
        let (original, stamps) = (original.clone(), stamps.clone());
        ContextEntryIds::lazy(Arc::new(move |messages: &[AgentMessage]| {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            assert_eq!(messages, original.as_slice());
            stamps.clone()
        }))
    };
    runner(vec![
        extension("a", EventKind::Context, replacer(steps[0].clone())),
        extension("b", EventKind::Context, replacer(steps[1].clone())),
    ])
    .emit_context(&original, source(calls.clone()), None)
    .await
    .unwrap();
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let captured = seen.clone();
    let observe: ExtensionHandler = Arc::new(move |event, _| {
        let ExtensionEvent::Context {
            messages,
            entry_ids,
            ..
        } = event
        else {
            panic!()
        };
        captured
            .lock()
            .unwrap()
            .push(entry_ids.get(messages).to_vec());
        Box::pin(async { Ok(EventResult::None) })
    });
    runner(vec![
        extension("a", EventKind::Context, replacer(steps[0].clone())),
        extension("b", EventKind::Context, replacer(steps[1].clone())),
        extension("c", EventKind::Context, observe.clone()),
        extension("d", EventKind::Context, observe),
    ])
    .emit_context(&original, source(calls.clone()), None)
    .await
    .unwrap();
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(*seen.lock().unwrap(), vec![eager.clone(), eager]);
}
/// The old dispatch stamped the messages before the first handler, so a handler that edits them
/// in place (no replacement) kept every stamp; the lazy source must see those dispatch-time
/// messages, not the edited ones.
#[tokio::test]
async fn lazy_context_entry_ids_ignore_in_place_edits_like_the_eager_stamp() {
    let user = |text: &str, timestamp: i64| {
        AgentMessage::Llm(Message::User(UserMessage {
            details: None,
            content: UserContent::Text(text.into()),
            timestamp,
        }))
    };
    let original = vec![user("one", 1), user("two", 2), user("three", 3)];
    let stamps = vec![
        Some("e1".to_owned()),
        Some("e2".to_owned()),
        Some("e3".to_owned()),
    ];
    // Like the session stamp: a position is stamped only where its message is the session's.
    let source = || {
        let (original, stamps) = (original.clone(), stamps.clone());
        ContextEntryIds::lazy(Arc::new(move |messages: &[AgentMessage]| {
            stamps
                .iter()
                .enumerate()
                .map(|(index, stamp)| {
                    stamp
                        .clone()
                        .filter(|_| messages.get(index) == original.get(index))
                })
                .collect()
        }))
    };
    let edit_in_place: ExtensionHandler = Arc::new(move |event, _| {
        let ExtensionEvent::Context { messages, .. } = event else {
            panic!()
        };
        messages[1] = user("edited", 2);
        Box::pin(async { Ok(EventResult::None) })
    });
    let replaced = vec![user("one", 1), user("edited", 2), user("changed", 3)];
    let replace: ExtensionHandler = {
        let replaced = replaced.clone();
        Arc::new(move |_, _| {
            let next = replaced.clone();
            Box::pin(async move {
                Ok(EventResult::Context {
                    messages: Some(next),
                })
            })
        })
    };
    let seen = Arc::new(Mutex::new(Vec::new()));
    let captured = seen.clone();
    let observe: ExtensionHandler = Arc::new(move |event, _| {
        let ExtensionEvent::Context {
            messages,
            entry_ids,
            ..
        } = event
        else {
            panic!()
        };
        captured
            .lock()
            .unwrap()
            .push(entry_ids.get(messages).to_vec());
        Box::pin(async { Ok(EventResult::None) })
    });
    // Eager: the dispatch stamps survive the in-place edit unchanged; the replacement then keeps
    // the stamps of the positions equal in the edited list and the replacement.
    let eager_after_edit = stamps.clone();
    let edited = [user("one", 1), user("edited", 2), user("three", 3)];
    let eager_after_replace: Vec<Option<String>> = replaced
        .iter()
        .enumerate()
        .map(|(index, message)| {
            eager_after_edit[index]
                .clone()
                .filter(|_| edited.get(index) == Some(message))
        })
        .collect();
    assert_eq!(
        eager_after_replace,
        [Some("e1".to_owned()), Some("e2".to_owned()), None]
    );
    runner(vec![
        extension("a", EventKind::Context, edit_in_place.clone()),
        extension("b", EventKind::Context, observe.clone()),
    ])
    .emit_context(&original, source(), None)
    .await
    .unwrap();
    runner(vec![
        extension("a", EventKind::Context, edit_in_place),
        extension("b", EventKind::Context, replace),
        extension("c", EventKind::Context, observe),
    ])
    .emit_context(&original, source(), None)
    .await
    .unwrap();
    assert_eq!(
        *seen.lock().unwrap(),
        vec![eager_after_edit, eager_after_replace]
    );
}
#[tokio::test]
async fn context_excludes_originating_extension() {
    let mut runner = runner(vec![extension("a", EventKind::Context, failure())]);
    runner
        .emit_context(&[], ContextEntryIds::default(), Some("a"))
        .await
        .unwrap();
    assert!(runner.errors.is_empty());
}
#[tokio::test]
async fn project_trust_first_decision_after_undecided_wins() {
    let handler = |trusted| -> ExtensionHandler {
        Arc::new(move |_, _| {
            Box::pin(async move {
                Ok(EventResult::ProjectTrust(ProjectTrustEventResult {
                    trusted,
                    remember: Some(true),
                }))
            })
        })
    };
    let result = runner(vec![
        extension(
            "a",
            EventKind::ProjectTrust,
            handler(TrustDecision::Undecided),
        ),
        extension("b", EventKind::ProjectTrust, handler(TrustDecision::No)),
        extension("c", EventKind::ProjectTrust, failure()),
    ])
    .emit_project_trust("/tmp".into())
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result.trusted, TrustDecision::No);
}
#[tokio::test]
async fn resources_preserve_scope_origin_and_order() {
    let handler: ExtensionHandler = Arc::new(|event, _| {
        Box::pin(async move {
            let ExtensionEvent::ResourcesDiscover(event) = event else {
                panic!()
            };
            assert!(event.scoped_entries);
            Ok(EventResult::ResourcesDiscover(ResourcesDiscoverResult {
                skill_paths: vec![
                    ResourceDiscoverEntry {
                        path: "one".into(),
                        scope: Some(SourceScope::User),
                    },
                    "two".to_string().into(),
                ],
                ..Default::default()
            }))
        })
    });
    let result = runner(vec![extension("a", EventKind::ResourcesDiscover, handler)])
        .emit_resources_discover("/tmp".into(), SessionReason::Startup)
        .await
        .unwrap();
    assert_eq!(result.skill_paths[0].scope, Some(SourceScope::User));
    assert_eq!(result.skill_paths[1].scope, None);
    assert_eq!(result.skill_paths[1].extension_path, "a");
}
#[tokio::test]
async fn resource_discovery_records_are_isolated_between_handlers() {
    let mutate: ExtensionHandler = Arc::new(|event, _| {
        Box::pin(async move {
            *event = ExtensionEvent::AgentStart;
            Ok(EventResult::None)
        })
    });
    let observe: ExtensionHandler = Arc::new(|event, _| {
        Box::pin(async move {
            let ExtensionEvent::ResourcesDiscover(event) = event else {
                panic!("fresh discovery record required")
            };
            assert_eq!(event.cwd, std::path::PathBuf::from("/tmp"));
            assert!(event.scoped_entries);
            Ok(EventResult::ResourcesDiscover(ResourcesDiscoverResult {
                hook_paths: vec!["hook".to_owned().into()],
                ..Default::default()
            }))
        })
    });
    let result = runner(vec![
        extension("a", EventKind::ResourcesDiscover, mutate),
        extension("b", EventKind::ResourcesDiscover, observe),
    ])
    .emit_resources_discover("/tmp".into(), SessionReason::Reload)
    .await
    .unwrap();
    assert_eq!(result.hook_paths[0].extension_path, "b");
}

struct GenerationExtension(Arc<std::sync::atomic::AtomicUsize>);
impl Extension for GenerationExtension {
    fn register(&self, api: &mut ExtensionApi) {
        let generation = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        api.register_command(
            "generation",
            Some(generation.to_string()),
            None,
            Arc::new(|_, _| Box::pin(async { Ok(()) })),
        );
    }
}

#[tokio::test]
async fn static_runtime_recreation_runs_factories_with_independent_generation() {
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let first = ExtensionRunner::from_static(
        vec![Box::new(GenerationExtension(count.clone()))],
        context(),
    );
    let next = first.recreate().await.unwrap();
    assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 2);
    first.invalidate("replaced");
    assert!(first.create_context().is_err());
    assert!(next.create_context().is_ok());
    assert_eq!(
        next.get_command("generation")
            .unwrap()
            .command
            .description
            .as_deref(),
        Some("1")
    );
    assert_eq!(
        first
            .get_command("generation")
            .unwrap()
            .command
            .description
            .as_deref(),
        Some("0")
    );
}

#[tokio::test]
async fn removal_notification_runs_after_invalidation_without_reviving_context() {
    let observed = Arc::new(Mutex::new(Vec::new()));
    let captured = observed.clone();
    let handler: ExtensionHandler = Arc::new(move |event, ctx| {
        assert!(ctx.actions().is_err());
        if let ExtensionEvent::SessionExtensionsRemoved { removed, .. } = event {
            captured.lock().unwrap().extend(removed.clone());
        }
        Box::pin(async { Ok(EventResult::None) })
    });
    let mut runner = runner(vec![extension(
        "removed",
        EventKind::SessionExtensionsRemoved,
        handler,
    )]);
    let actions = Arc::new(ContextActions {
        revision: std::sync::atomic::AtomicU64::new(0),
        aborted: Mutex::new(None),
        monitor: Mutex::new(None),
        activity: Default::default(),
    });
    runner.bind_context_actions(actions).unwrap();
    runner.invalidate("replaced");
    runner
        .emit_removed_extensions(
            SessionReason::Reload,
            vec![ExtensionIdentity {
                path: "removed".into(),
                resolved_path: "removed".into(),
            }],
        )
        .await;
    assert_eq!(observed.lock().unwrap()[0].path, "removed");
}

#[test]
fn mcp_servers_first_wins_and_context_exposes_aggregate() {
    let mut a = extension("a", EventKind::AgentStart, none());
    let mut b = extension("b", EventKind::AgentStart, none());
    for ext in [&mut a, &mut b] {
        ext.mcp_servers.push(RegisteredMcpServerDeclaration {
            name: "dup".into(),
            config: McpServerDeclaration {
                command: Some(ext.identity.path.clone()),
                ..Default::default()
            },
            extension_path: ext.identity.path.clone(),
            registration_cwd: "/tmp".into(),
        });
    }
    let runner = runner(vec![a, b]);
    assert_eq!(runner.get_registered_mcp_servers().len(), 1);
    assert_eq!(
        runner.create_context().unwrap().registered_mcp_servers[0]
            .config
            .command
            .as_deref(),
        Some("a")
    );
}
#[test]
fn mcp_servers_empty_without_declarations() {
    assert!(runner(vec![]).get_registered_mcp_servers().is_empty());
}
#[test]
fn command_duplicates_receive_insertion_order_suffixes() {
    let mut a = extension("a", EventKind::AgentStart, none());
    let mut b = extension("b", EventKind::AgentStart, none());
    for ext in [&mut a, &mut b] {
        ext.commands.push(RegisteredCommand {
            name: "same".into(),
            source_info: ext.source_info.clone(),
            description: Some(ext.identity.path.clone()),
            argument_hint: None,
            handler: Arc::new(|_, _| Box::pin(async { Ok(()) })),
        });
    }
    let runner = runner(vec![a, b]);
    assert_eq!(
        runner
            .get_registered_commands()
            .iter()
            .map(|c| c.invocation_name.as_str())
            .collect::<Vec<_>>(),
        vec!["same:1", "same:2"]
    );
    assert_eq!(
        runner
            .get_command("same:2")
            .unwrap()
            .command
            .description
            .as_deref(),
        Some("b")
    );
    assert!(runner.get_command("same").is_none());
}
#[test]
fn context_live_idle_and_compaction_actions() {
    let state = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let mut ctx = context();
    let idle = Arc::clone(&state);
    let compacting = Arc::clone(&state);
    ctx.is_idle_fn = Arc::new(move || idle.load(std::sync::atomic::Ordering::SeqCst));
    ctx.is_compacting_fn = Arc::new(move || compacting.load(std::sync::atomic::Ordering::SeqCst));
    let runner = ExtensionRunner::new(
        vec![],
        ExtensionRuntime::default(),
        EventBus::default(),
        ctx,
    );
    let ctx = runner.create_context().unwrap();
    assert!(ctx.is_idle());
    state.store(false, std::sync::atomic::Ordering::SeqCst);
    assert!(!ctx.is_idle());
    assert!(!ctx.is_compacting());
}
#[test]
fn context_signal_observes_cancellation() {
    let mut ctx = context();
    let signal = AbortSignal::default();
    ctx.signal = Some(signal.clone());
    assert!(!ctx.signal.as_ref().unwrap().is_aborted());
    signal.abort();
    assert!(ctx.signal.as_ref().unwrap().is_aborted());
}
#[test]
fn context_print_mode_and_tool_context_contract() {
    let ctx = context();
    assert_eq!(ctx.mode, ExtensionMode::Print);
    assert!(!ctx.has_ui);
    assert_eq!(ToolContext::cwd(&ctx), Path::new("/tmp"));
    assert_eq!(ToolContext::session_manager(&ctx).session_id(), "session");
}
#[test]
fn invalidated_runner_rejects_new_context() {
    let runner = runner(vec![]);
    runner.invalidate("stale");
    assert_eq!(runner.create_context().err().unwrap().message, "stale");
}

#[test]
fn set_extension_mode_reflects_mode_and_ui_presence_in_created_context() {
    let mut runner = runner(vec![]);
    for (mode, has_ui) in [
        (ExtensionMode::Rpc, true),
        (ExtensionMode::Print, false),
        (ExtensionMode::Json, false),
        (ExtensionMode::Tui, true),
    ] {
        runner
            .set_extension_mode(mode, has_ui)
            .expect("active runtime");
        let context = runner.create_context().expect("context");
        assert_eq!(context.mode, mode);
        assert_eq!(context.has_ui, has_ui);
    }
}

#[test]
fn clone_taken_before_binding_observes_later_mode_and_ui() {
    let mut runner = runner(vec![]);
    let tool_runner = runner.clone();
    assert_eq!(
        tool_runner.create_context().expect("context").mode,
        ExtensionMode::Print
    );
    let ui: Arc<dyn ExtensionUi> = Arc::new(TestUi);
    runner.bind_ui(Arc::clone(&ui)).expect("active runtime");
    runner
        .set_extension_mode(ExtensionMode::Tui, true)
        .expect("active runtime");
    let context = tool_runner.create_context().expect("context");
    assert_eq!(context.mode, ExtensionMode::Tui);
    assert!(context.has_ui);
    // Binding installs the lifecycle wrapper; pre-existing clones must see that
    // same wrapper, rather than retaining their original UI.
    let bound = runner.create_context().expect("bound context");
    assert!(Arc::ptr_eq(&context.ui, &bound.ui));
    assert!(std::ptr::eq(
        context.ui.factories().expect("bound UI factories"),
        bound.ui.factories().expect("runner UI factories"),
    ));
}

#[tokio::test]
async fn retained_api_event_registration_updates_an_existing_runner() {
    let mut runner = runner(vec![]);
    let scope = runner.runtime.registration_scope();
    let mut api = ExtensionApi::new(
        LoadedExtension::new("late", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        scope.clone(),
    );
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let first = calls.clone();
    api.on(
        EventKind::AgentStart,
        Arc::new(move |_, _| {
            first.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Ok(EventResult::None) })
        }),
    );
    scope.commit_registration().unwrap();
    Arc::make_mut(&mut runner.extensions).push(api.registered.clone());
    runner.emit(ExtensionEvent::AgentStart).await.unwrap();
    let second = calls.clone();
    api.on(
        EventKind::AgentStart,
        Arc::new(move |_, _| {
            second.fetch_add(10, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Ok(EventResult::None) })
        }),
    );
    assert!(runner.has_handlers(EventKind::AgentStart));
    runner.emit(ExtensionEvent::AgentStart).await.unwrap();
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 12);
}

#[tokio::test]
async fn invalidated_empty_dispatch_and_handled_input_reject_stale_results() {
    let mut empty = runner(vec![]);
    empty.invalidate("stale");
    assert_eq!(
        empty
            .emit_context(&[], ContextEntryIds::default(), None)
            .await
            .unwrap_err()
            .message,
        "stale"
    );
    assert_eq!(
        empty.emit_input(input()).await.unwrap_err().message,
        "stale"
    );
    assert_eq!(
        empty
            .emit_resources_discover("/tmp".into(), SessionReason::Startup)
            .await
            .unwrap_err()
            .message,
        "stale"
    );
    assert_eq!(
        empty
            .emit_user_bash("true".into(), false, "/tmp".into())
            .await
            .err()
            .unwrap()
            .message,
        "stale"
    );
    let mut active = runner(vec![]);
    let runtime = active.runtime.clone();
    Arc::make_mut(&mut active.extensions).push(extension(
        "invalidate",
        EventKind::Input,
        Arc::new(move |_, _| {
            let runtime = runtime.clone();
            Box::pin(async move {
                runtime.invalidate("replaced during input");
                Ok(EventResult::Input(InputEventResult::Handled))
            })
        }),
    ));
    assert_eq!(
        active.emit_input(input()).await.unwrap_err().message,
        "replaced during input"
    );
}

#[tokio::test]
async fn idle_wait_rejects_context_invalidated_during_host_wait() {
    let mut runner = runner(vec![]);
    runner
        .bind_context_actions(Arc::new(ContextActions {
            revision: std::sync::atomic::AtomicU64::new(0),
            aborted: Mutex::new(None),
            monitor: Mutex::new(None),
            activity: Default::default(),
        }))
        .unwrap();
    let mut ctx = runner.create_context().unwrap();
    let runtime = runner.runtime.clone();
    ctx.wait_for_idle_fn = Arc::new(move || {
        let runtime = runtime.clone();
        Box::pin(async move {
            runtime.invalidate("replaced during idle wait");
        })
    });
    let result = tokio::spawn(async move {
        ctx.wait_for_idle().await;
    })
    .await;
    let panic = result.unwrap_err().into_panic();
    assert_eq!(
        panic.downcast_ref::<ExtensionFailure>().unwrap().message,
        "replaced during idle wait"
    );
}

#[tokio::test]
async fn shutdown_budget_is_resolved_only_when_handlers_exist() {
    let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = reads.clone();
    let mut runner = runner(vec![]);
    runner.set_shutdown_budget_resolver(Arc::new(move || {
        observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        (0, 25)
    }));
    let event = || {
        ExtensionEvent::SessionShutdown(SessionShutdownEvent {
            reason: SessionReason::Quit,
            target_session_file: None,
            signal: None,
        })
    };
    runner.emit(event()).await.unwrap();
    assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 0);
    Arc::make_mut(&mut runner.extensions).push(extension(
        "handler",
        EventKind::SessionShutdown,
        none(),
    ));
    runner.emit(event()).await.unwrap();
    assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(
        (runner.shutdown_warn_ms, runner.shutdown_timeout_ms),
        (0, 25)
    );
}

#[test]
fn retained_tool_context_getters_reject_invalidated_runtime() {
    let mut runner = runner(vec![]);
    runner
        .bind_context_actions(Arc::new(ContextActions {
            revision: std::sync::atomic::AtomicU64::new(0),
            aborted: Mutex::new(None),
            monitor: Mutex::new(None),
            activity: Default::default(),
        }))
        .unwrap();
    let context = runner.create_context().unwrap();
    runner.invalidate("replaced");
    let tool: &dyn ToolContext = &context;
    for getter in [
        Box::new(|| {
            tool.cwd();
        }) as Box<dyn Fn()>,
        Box::new(|| {
            tool.model();
        }),
        Box::new(|| {
            tool.thinking_level();
        }),
        Box::new(|| {
            tool.session_manager();
        }),
        Box::new(|| {
            tool.goal_store_file();
        }),
    ] {
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(getter)).unwrap_err();
        assert_eq!(
            panic.downcast_ref::<ExtensionFailure>().unwrap().message,
            "replaced"
        );
    }
}
/// A host session that records each overridden read it answers. Its copying reads panic, so a
/// wrapper that falls back to a trait default (which copies `get_entries()` / `get_branch()`)
/// fails the test instead of silently answering from the copy.
#[derive(Default)]
struct ForwardProbe {
    calls: Mutex<Vec<&'static str>>,
}
impl ForwardProbe {
    fn hit(&self, name: &'static str) {
        self.calls.lock().expect("forward probe log").push(name);
    }
}
impl ToolSessionManager for ForwardProbe {
    fn session_id(&self) -> &str {
        self.hit("session_id");
        "probe"
    }
    fn session_file(&self) -> Option<&Path> {
        self.hit("session_file");
        None
    }
}
impl SessionManager for ForwardProbe {
    fn get_session_dir(&self) -> Option<std::path::PathBuf> {
        self.hit("get_session_dir");
        None
    }
    fn get_entries(&self) -> Vec<SessionEntry> {
        panic!("get_entries copied the whole history")
    }
    fn get_entries_of_kinds(&self, _: &[&str]) -> Vec<SessionEntry> {
        self.hit("get_entries_of_kinds");
        Vec::new()
    }
    fn find_latest_custom_data(&self, _: &str, _: &mut CustomDataPick<'_>) -> Option<JsonValue> {
        self.hit("find_latest_custom_data");
        None
    }
    fn for_each_entry(&self, _: &mut dyn FnMut(SessionEntry)) {
        self.hit("for_each_entry");
    }
    fn for_each_entry_where(&self, _: &SessionEntryFilter<'_>, _: &mut dyn FnMut(SessionEntry)) {
        self.hit("for_each_entry_where");
    }
    fn for_each_entry_rev_where(
        &self,
        _: &SessionEntryFilter<'_>,
        _: &mut SessionEntryRevVisit<'_>,
    ) {
        self.hit("for_each_entry_rev_where");
    }
    fn build_context_messages(&self) -> Option<Vec<JsonValue>> {
        self.hit("build_context_messages");
        Some(Vec::new())
    }
    fn get_branch(&self) -> Vec<SessionEntry> {
        panic!("get_branch copied the whole branch")
    }
    fn has_entry(&self, _: &str) -> bool {
        self.hit("has_entry");
        true
    }
    fn reduce_history(
        &self,
        initial: JsonValue,
        _: &mut dyn FnMut(JsonValue, &SessionEntry) -> JsonValue,
    ) -> JsonValue {
        self.hit("reduce_history");
        initial
    }
    fn get_usage_totals(&self) -> Option<JsonValue> {
        self.hit("get_usage_totals");
        Some(JsonValue::Null)
    }
    fn get_branch_tail(
        &self,
        _: usize,
        _: &mut dyn FnMut(&JsonValue) -> bool,
    ) -> (usize, Vec<SessionEntry>) {
        self.hit("get_branch_tail");
        (7, Vec::new())
    }
    fn get_branch_tail_where(
        &self,
        _: &SessionEntryFilter<'_>,
        _: &mut dyn FnMut(&JsonValue) -> bool,
    ) -> Vec<SessionEntry> {
        self.hit("get_branch_tail_where");
        Vec::new()
    }
    fn get_latest_branch_entry_of_kind(&self, _: &str) -> Option<SessionEntry> {
        self.hit("get_latest_branch_entry_of_kind");
        None
    }
    fn visit_branch_unmaterialized(&self, _: &mut dyn FnMut(&JsonValue)) {
        self.hit("visit_branch_unmaterialized");
    }
    fn get_context_agent_messages(&self) -> Option<Vec<AgentMessage>> {
        self.hit("get_context_agent_messages");
        Some(Vec::new())
    }
    fn get_leaf_id(&self) -> Option<String> {
        self.hit("get_leaf_id");
        None
    }
    fn get_session_name(&self) -> Option<String> {
        self.hit("get_session_name");
        None
    }
    fn is_child_session(&self) -> bool {
        self.hit("is_child_session");
        false
    }
    fn fork_provenance(&self) -> Option<ForkProvenance> {
        self.hit("fork_provenance");
        None
    }
}

/// `bind_context_actions` wraps every extension's `ctx.session_manager`; the wrapper must forward
/// each overridable read to the host instead of answering it with a trait default that copies the
/// whole history or branch.
#[test]
fn context_session_manager_forwards_every_overridable_read() {
    let probe = Arc::new(ForwardProbe::default());
    let mut ctx = context();
    ctx.session_manager = probe.clone();
    let mut runner = ExtensionRunner::new(
        vec![],
        ExtensionRuntime::default(),
        EventBus::default(),
        ctx,
    );
    runner
        .bind_context_actions(Arc::new(ContextActions {
            revision: std::sync::atomic::AtomicU64::new(0),
            aborted: Mutex::new(None),
            monitor: Mutex::new(None),
            activity: Default::default(),
        }))
        .unwrap();
    let session = runner.create_context().unwrap().session_manager;
    probe.calls.lock().unwrap().clear();

    assert_eq!(session.session_id(), "probe");
    assert!(session.session_file().is_none());
    assert!(session.get_session_dir().is_none());
    assert!(session.get_entries_of_kinds(&["custom"]).is_empty());
    assert!(
        session
            .find_latest_custom_data("x", &mut |_| None)
            .is_none()
    );
    session.for_each_entry(&mut |_| {});
    session.for_each_entry_where(&|_| true, &mut |_| {});
    session.for_each_entry_rev_where(&|_| true, &mut |_| std::ops::ControlFlow::Continue(()));
    assert_eq!(session.build_context_messages(), Some(Vec::new()));
    assert!(session.has_entry("id"));
    assert_eq!(
        session.reduce_history(JsonValue::Bool(true), &mut |acc, _| acc),
        JsonValue::Bool(true)
    );
    assert_eq!(session.get_usage_totals(), Some(JsonValue::Null));
    assert_eq!(session.get_branch_tail(0, &mut |_| true).0, 7);
    assert!(
        session
            .get_branch_tail_where(&|_| true, &mut |_| true)
            .is_empty()
    );
    assert!(session.get_latest_branch_entry_of_kind("custom").is_none());
    session.visit_branch_unmaterialized(&mut |_| {});
    assert!(
        session
            .get_context_agent_messages()
            .is_some_and(|messages| messages.is_empty())
    );
    assert!(session.get_leaf_id().is_none());
    assert!(session.get_session_name().is_none());
    assert!(!session.is_child_session());
    assert!(session.fork_provenance().is_none());

    assert_eq!(
        *probe.calls.lock().unwrap(),
        [
            "session_id",
            "session_file",
            "get_session_dir",
            "get_entries_of_kinds",
            "find_latest_custom_data",
            "for_each_entry",
            "for_each_entry_where",
            "for_each_entry_rev_where",
            "build_context_messages",
            "has_entry",
            "reduce_history",
            "get_usage_totals",
            "get_branch_tail",
            "get_branch_tail_where",
            "get_latest_branch_entry_of_kind",
            "visit_branch_unmaterialized",
            "get_context_agent_messages",
            "get_leaf_id",
            "get_session_name",
            "is_child_session",
            "fork_provenance",
        ]
    );
}

#[test]
fn retained_context_actions_cannot_bypass_runtime_invalidation() {
    let mut runner = runner(vec![]);
    let host = Arc::new(ContextActions {
        revision: std::sync::atomic::AtomicU64::new(0),
        aborted: Mutex::new(None),
        monitor: Mutex::new(None),
        activity: Default::default(),
    });
    runner.bind_context_actions(host.clone()).unwrap();
    let context = runner.create_context().unwrap();
    let actions = context.actions().unwrap();
    runner.invalidate("replaced");
    for operation in [
        Box::new(|| {
            actions.get_model();
        }) as Box<dyn Fn()>,
        Box::new(|| {
            actions.get_message_revision();
        }),
        Box::new(|| {
            actions.abort(None);
        }),
        Box::new(|| {
            actions.kernel_tools();
        }),
    ] {
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(operation)).unwrap_err();
        assert_eq!(
            panic.downcast_ref::<ExtensionFailure>().unwrap().message,
            "replaced"
        );
    }
    assert!(host.aborted.lock().unwrap().is_none());
}

#[tokio::test(start_paused = true)]
async fn shutdown_hard_cap_aborts_and_runs_next_handler() {
    let signal = Arc::new(Mutex::new(None));
    let capture = Arc::clone(&signal);
    let hung: ExtensionHandler = Arc::new(move |event, _| {
        let capture = Arc::clone(&capture);
        Box::pin(async move {
            let ExtensionEvent::SessionShutdown(event) = event else {
                panic!()
            };
            *capture.lock().unwrap() = event.signal.clone();
            std::future::pending().await
        })
    });
    let seen = Arc::new(Mutex::new(false));
    let capture = Arc::clone(&seen);
    let good: ExtensionHandler = Arc::new(move |_, _| {
        let capture = Arc::clone(&capture);
        Box::pin(async move {
            *capture.lock().unwrap() = true;
            Ok(EventResult::None)
        })
    });
    let mut runner = runner(vec![
        extension("hung", EventKind::SessionShutdown, hung),
        extension("good", EventKind::SessionShutdown, good),
    ]);
    runner.shutdown_warn_ms = 0;
    runner.shutdown_timeout_ms = 50;
    runner
        .emit(ExtensionEvent::SessionShutdown(SessionShutdownEvent {
            reason: SessionReason::Quit,
            target_session_file: None,
            signal: None,
        }))
        .await
        .unwrap();
    assert!(*seen.lock().unwrap());
    assert!(signal.lock().unwrap().as_ref().unwrap().is_aborted());
    assert_eq!(runner.errors[0].error, "handler timed out after 50ms");
}
#[tokio::test(start_paused = true)]
async fn shutdown_warning_event_releases_handler_without_error() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let wait = Arc::clone(&gate);
    let handler: ExtensionHandler = Arc::new(move |_, _| {
        let wait = Arc::clone(&wait);
        Box::pin(async move {
            wait.notified().await;
            Ok(EventResult::None)
        })
    });
    let mut runner = runner(vec![extension("slow", EventKind::SessionShutdown, handler)]);
    runner.shutdown_warn_ms = 5;
    runner.set_warning_listener(Some(Arc::new(move |_| gate.notify_one())));
    runner
        .emit(ExtensionEvent::SessionShutdown(SessionShutdownEvent {
            reason: SessionReason::Reload,
            target_session_file: None,
            signal: None,
        }))
        .await
        .unwrap();
    assert_eq!(runner.warnings.len(), 1);
    assert!(runner.errors.is_empty());
}
#[tokio::test]
async fn shutdown_fast_handler_keeps_signal_unaborted() {
    let handler: ExtensionHandler = Arc::new(|event, _| {
        Box::pin(async move {
            let ExtensionEvent::SessionShutdown(event) = event else {
                panic!()
            };
            assert_eq!(event.reason, SessionReason::New);
            assert!(!event.signal.as_ref().unwrap().is_aborted());
            Ok(EventResult::None)
        })
    });
    let mut runner = runner(vec![extension("fast", EventKind::SessionShutdown, handler)]);
    runner
        .emit(ExtensionEvent::SessionShutdown(SessionShutdownEvent {
            reason: SessionReason::New,
            target_session_file: Some("next".into()),
            signal: None,
        }))
        .await
        .unwrap();
    assert!(runner.errors.is_empty());
    assert!(runner.warnings.is_empty());
}
#[tokio::test]
async fn shutdown_error_preserves_extension_error_shape() {
    let mut runner = runner(vec![extension(
        "bad",
        EventKind::SessionShutdown,
        failure(),
    )]);
    runner
        .emit(ExtensionEvent::SessionShutdown(SessionShutdownEvent {
            reason: SessionReason::Quit,
            target_session_file: None,
            signal: None,
        }))
        .await
        .unwrap();
    assert_eq!(runner.errors[0].event, "session_shutdown");
    assert_eq!(runner.errors[0].stack.as_deref(), Some("test-stack"));
}
#[tokio::test(start_paused = true)]
async fn shutdown_runs_distinct_extensions_concurrently_without_starving_later_ones() {
    let hung: ExtensionHandler = Arc::new(|_, _| Box::pin(async { std::future::pending().await }));
    let fast_completed = Arc::new(Mutex::new(false));
    let capture = Arc::clone(&fast_completed);
    let fast: ExtensionHandler = Arc::new(move |_, _| {
        let capture = Arc::clone(&capture);
        Box::pin(async move {
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
            *capture.lock().unwrap() = true;
            Ok(EventResult::None)
        })
    });
    let mut runner = runner(vec![
        extension("hung", EventKind::SessionShutdown, hung),
        extension("fast", EventKind::SessionShutdown, fast),
    ]);
    runner.shutdown_warn_ms = 0;
    runner.shutdown_timeout_ms = 1_000;
    runner.set_shutdown_quit_budget_resolver(Arc::new(|| 100));
    let started = tokio::time::Instant::now();
    runner
        .emit_session_shutdown_event(
            SessionShutdownEvent {
                reason: SessionReason::Quit,
                target_session_file: None,
                signal: None,
            },
            true,
        )
        .await
        .unwrap();
    assert!(
        *fast_completed.lock().unwrap(),
        "a slow/hung earlier extension must not starve a later extension under QuitDeadline"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_millis(120),
        "distinct extensions must shut down concurrently rather than summing durations (elapsed: {:?})",
        started.elapsed()
    );
}
#[tokio::test]
async fn shutdown_keeps_same_extension_handlers_sequential() {
    let order = Arc::new(Mutex::new(Vec::<u32>::new()));
    let first_order = Arc::clone(&order);
    let second_order = Arc::clone(&order);
    let mut ext = maho_ext_api::LoadedExtension::new(
        "<test:multi>",
        std::path::PathBuf::from("/tmp"),
        Default::default(),
    );
    ext.handlers.insert(
        EventKind::SessionShutdown,
        vec![
            Arc::new(move |_, _| {
                let order = Arc::clone(&first_order);
                Box::pin(async move {
                    tokio::task::yield_now().await;
                    order.lock().unwrap().push(1);
                    Ok(EventResult::None)
                })
            }),
            Arc::new(move |_, _| {
                let order = Arc::clone(&second_order);
                Box::pin(async move {
                    order.lock().unwrap().push(2);
                    Ok(EventResult::None)
                })
            }),
        ],
    );
    let mut runner = runner(vec![ext]);
    runner
        .emit(ExtensionEvent::SessionShutdown(SessionShutdownEvent {
            reason: SessionReason::Quit,
            target_session_file: None,
            signal: None,
        }))
        .await
        .unwrap();
    assert_eq!(*order.lock().unwrap(), vec![1, 2]);
}
#[test]
fn extension_error_runtime_with_event() {
    assert_eq!(
        format_extension_error_headline(&ExtensionError {
            extension_path: "<runtime>".into(),
            event: "title".into(),
            error: "boom".into(),
            stack: None
        }),
        "Runtime error (title): boom"
    );
}
#[test]
fn extension_error_runtime_without_event() {
    assert_eq!(
        format_extension_error_headline(&ExtensionError {
            extension_path: "<runtime>".into(),
            event: "".into(),
            error: "boom".into(),
            stack: None
        }),
        "Runtime error: boom"
    );
}
#[test]
fn extension_error_real_extension_framing() {
    assert_eq!(
        format_extension_error_headline(&ExtensionError {
            extension_path: "/ext.ts".into(),
            event: "tool_call".into(),
            error: "boom".into(),
            stack: None
        }),
        "Extension \"/ext.ts\" error: boom"
    );
}
#[test]
fn extension_error_strips_hostile_control_sequences() {
    let error = ExtensionError { extension_path: "<runtime>".into(), event: "title".into(), error: "Overloaded\u{1b}]52;c;Zm9v\u{7}\u{1b}]0;pwned\u{1b}\\\u{1b}]8;;https://evil\u{7}link\u{1b}]8;;\u{7}\u{1b}[31mred\u{1b}[0m\u{9b}2Jclear\0\u{8}\u{7f}tail".into(), stack: None };
    assert_eq!(
        format_extension_error_headline(&error),
        "Runtime error (title): Overloadedlinkredcleartail"
    );
}
#[test]
fn extension_error_sanitizes_path_and_event() {
    assert_eq!(
        format_extension_error_headline(&ExtensionError {
            extension_path: "/ext\u{1b}]52;c;Zm9v\u{7}.ts".into(),
            event: "tool\u{1b}[31m_call".into(),
            error: "boom".into(),
            stack: None
        }),
        "Extension \"/ext.ts\" error: boom"
    );
}

#[tokio::test]
async fn static_registration_executes_real_extension_traits_in_order() {
    struct Append(&'static str);
    impl Extension for Append {
        fn register(&self, api: &mut ExtensionApi) {
            api.on(EventKind::BeforeAgentStart, prompt(self.0));
        }
    }
    let mut runner = ExtensionRunner::from_static(
        vec![Box::new(Append("1")), Box::new(Append("2"))],
        context(),
    );
    assert_eq!(
        runner
            .emit_before_agent_start(before())
            .await
            .unwrap()
            .unwrap()
            .system_prompt
            .as_deref(),
        Some("base12")
    );
}
#[tokio::test]
async fn message_end_chains_same_role_replacements() {
    let handler = |text: &'static str| -> ExtensionHandler {
        Arc::new(move |_, _| {
            Box::pin(async move {
                Ok(EventResult::MessageEnd {
                    message: Some(AgentMessage::Llm(Message::User(UserMessage {
                        details: None,
                        content: UserContent::Text(text.into()),
                        timestamp: 1,
                    }))),
                })
            })
        })
    };
    let original = AgentMessage::Llm(Message::User(UserMessage {
        details: None,
        content: UserContent::Text("original".into()),
        timestamp: 1,
    }));
    let result = runner(vec![
        extension("a", EventKind::MessageEnd, handler("one")),
        extension("b", EventKind::MessageEnd, handler("two")),
    ])
    .emit_message_end(original)
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        result,
        AgentMessage::Llm(Message::User(UserMessage {
            details: None,
            content: UserContent::Text("two".into()),
            timestamp: 1
        }))
    );
}
#[tokio::test]
async fn message_end_no_replacement_returns_none() {
    let original = AgentMessage::Llm(Message::User(UserMessage {
        details: None,
        content: UserContent::Text("original".into()),
        timestamp: 1,
    }));
    assert!(
        runner(vec![extension("a", EventKind::MessageEnd, none())])
            .emit_message_end(original)
            .await
            .unwrap()
            .is_none()
    );
}
#[tokio::test]
async fn message_end_event_replacement_does_not_change_later_handler_input() {
    let original = AgentMessage::Llm(Message::User(UserMessage {
        details: None,
        content: UserContent::Text("original".into()),
        timestamp: 1,
    }));
    let mutation: ExtensionHandler = Arc::new(|event, _| {
        Box::pin(async move {
            *event = ExtensionEvent::AgentStart;
            Ok(EventResult::None)
        })
    });
    let expected = original.clone();
    let observe: ExtensionHandler = Arc::new(move |event, _| {
        let expected = expected.clone();
        Box::pin(async move {
            let ExtensionEvent::MessageEnd { message } = event else {
                panic!("event replacement escaped its handler")
            };
            assert_eq!(*message, expected);
            Ok(EventResult::None)
        })
    });
    assert!(
        runner(vec![
            extension("mutation", EventKind::MessageEnd, mutation),
            extension("observe", EventKind::MessageEnd, observe)
        ])
        .emit_message_end(original)
        .await
        .unwrap()
        .is_none()
    );
}
#[test]
fn mcp_collision_diagnostic_names_both_owners() {
    let mut a = extension("a", EventKind::AgentStart, none());
    let mut b = extension("b", EventKind::AgentStart, none());
    for ext in [&mut a, &mut b] {
        ext.mcp_servers.push(RegisteredMcpServerDeclaration {
            name: "dup".into(),
            config: McpServerDeclaration::default(),
            extension_path: ext.identity.path.clone(),
            registration_cwd: "/tmp".into(),
        });
    }
    let warnings = runner(vec![a, b]).get_mcp_server_diagnostics();
    assert_eq!(
        warnings,
        vec!["MCP server 'dup' declared by both a and b; keeping first declaration from a."]
    );
}
#[test]
fn tools_first_wins_with_non_builtin_override() {
    let tool = |description: &str| {
        ToolDefinition::new(
            "shared",
            description,
            JsonValue::Object(Default::default()),
            Arc::new(|_| Box::pin(async { Ok(ToolResult::text("ok")) })),
        )
    };
    let mut a = extension("a", EventKind::AgentStart, none());
    let mut b = extension("b", EventKind::AgentStart, none());
    a.source_info.source = "builtin".into();
    a.tools.push(RegisteredTool {
        definition: tool("builtin"),
        source_info: a.source_info.clone(),
    });
    b.tools.push(RegisteredTool {
        definition: tool("user"),
        source_info: b.source_info.clone(),
    });
    let runner = runner(vec![a, b]);
    assert_eq!(runner.get_all_tools()[0].description, "user");
    assert_eq!(
        runner.get_tool_definition("shared").unwrap().description,
        "builtin"
    );
}
#[test]
fn normalized_tool_metadata_discards_non_search_text() {
    let mut tool = ToolDefinition::new(
        "test",
        "test",
        JsonValue::Object(Default::default()),
        Arc::new(|_| Box::pin(async { Ok(ToolResult::text("ok")) })),
    );
    tool.search_text = Some("hidden".into());
    tool.allow_lazy_activation = Some(false);
    let info = normalize_tool_exposure(&tool, SourceInfo::default());
    assert_eq!(info.exposure, ToolExposure::Direct);
    assert_eq!(info.search_text, None);
    assert!(!info.allow_lazy_activation);
    tool.exposure = Some(ToolExposure::Search);
    assert_eq!(
        normalize_tool_exposure(&tool, SourceInfo::default())
            .search_text
            .as_deref(),
        Some("hidden")
    );
}
#[test]
fn flags_first_definition_wins_across_extensions() {
    let mut a = extension("a", EventKind::AgentStart, none());
    let mut b = extension("b", EventKind::AgentStart, none());
    for ext in [&mut a, &mut b] {
        ext.flags.push(ExtensionFlag {
            name: "shared".into(),
            description: Some(ext.identity.path.clone()),
            kind: FlagType::Boolean {
                default: Some(true),
            },
            extension_path: ext.identity.path.clone(),
            hidden: false,
        });
    }
    assert_eq!(
        runner(vec![a, b]).get_flags()["shared"]
            .description
            .as_deref(),
        Some("a")
    );
}
#[test]
fn renderers_first_owner_and_options_stay_together() {
    let mut a = extension("a", EventKind::AgentStart, none());
    let mut b = extension("b", EventKind::AgentStart, none());
    a.message_renderers
        .insert("custom".into(), Arc::new(|_, _, _| None));
    a.entry_renderers
        .insert("custom".into(), Arc::new(|_, _, _| None));
    b.entry_renderers
        .insert("custom".into(), Arc::new(|_, _, _| None));
    b.entry_renderer_options
        .insert("custom".into(), EntryRendererOptions::default());
    let runner = runner(vec![a, b]);
    assert!(runner.get_message_renderer("custom").is_some());
    assert!(runner.get_entry_renderer("custom").is_some());
    assert!(runner.get_entry_renderer_options("custom").is_none());
    assert!(runner.get_entry_renderer("missing").is_none());
}
#[test]
fn extension_actions_reject_before_binding_and_after_invalidation() {
    let runtime = ExtensionRuntime::default();
    let api = ExtensionApi::new(
        LoadedExtension::new("a", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        runtime.clone(),
    );
    assert!(api.append_entry("state", None).is_err());
    runtime.invalidate("stale");
    assert_eq!(api.get_all_tools().unwrap_err().message, "stale");
}
#[tokio::test]
async fn wait_for_idle_uses_host_event_signal() {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let receiver = Arc::new(Mutex::new(Some(receiver)));
    let mut ctx = context();
    ctx.wait_for_idle_fn = Arc::new(move || {
        let receiver = receiver.lock().unwrap().take().unwrap();
        Box::pin(async move {
            receiver.await.unwrap();
        })
    });
    sender.send(()).unwrap();
    ctx.wait_for_idle().await;
}
#[test]
fn widgets_support_both_senpi_placements() {
    assert_eq!(WidgetPlacement::default().as_str(), "aboveEditor");
    assert_eq!(WidgetPlacement::BelowEditor.as_str(), "belowEditor");
}
#[test]
fn extension_error_normalizes_carriage_returns_and_spaces() {
    assert_eq!(
        format_extension_error_headline(&ExtensionError {
            extension_path: "/ext.ts".into(),
            event: "x".into(),
            error: "a\r\nb\rc\t  d".into(),
            stack: None
        }),
        "Extension \"/ext.ts\" error: a\nb\nc d"
    );
}

#[tokio::test]
async fn model_select_merges_partial_results_and_preserves_null_reset() {
    let model = Model {
        id: "test".into(),
        name: "test".into(),
        api: "openai-completions".into(),
        provider: "test".into(),
        base_url: "https://example.test".into(),
        reasoning: false,
        thinking_level_map: None,
        prompt_cache: None,
        supports_assistant_prefill: None,
        input: vec![],
        cost: Default::default(),
        context_window: 1000,
        max_tokens: 100,
        sampling_params: None,
        headers: None,
        cache_retention: None,
        upstream_model_id: None,
        service_tier: None,
        recover_text_tool_calls: None,
        compat: None,
        default_thinking_level: None,
        input_limits: None,
        deprecated: None,
    };
    let first: ExtensionHandler = Arc::new(|_, _| {
        Box::pin(async {
            Ok(EventResult::ModelSelect(ModelSelectEventResult {
                system_prompt: Some(None),
                system_prompt_name: None,
            }))
        })
    });
    let second: ExtensionHandler = Arc::new(|event, ctx| {
        Box::pin(async move {
            let ExtensionEvent::ModelSelect(event) = event else {
                panic!()
            };
            assert_eq!(event.system_prompt_options, ctx.get_system_prompt_options());
            Ok(EventResult::ModelSelect(ModelSelectEventResult {
                system_prompt: None,
                system_prompt_name: Some("default".into()),
            }))
        })
    });
    let result = runner(vec![
        extension("a", EventKind::ModelSelect, first),
        extension("b", EventKind::ModelSelect, second),
    ])
    .emit_model_select(ModelSelectEvent {
        model,
        previous_model: None,
        source: ModelSelectSource::Set,
        system_prompt: "old".into(),
        system_prompt_options: Default::default(),
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result.system_prompt, Some(None));
    assert_eq!(result.system_prompt_name.as_deref(), Some("default"));
}
#[test]
fn bus_panics_are_isolated_and_invalidation_unsubscribes() {
    let runner = runner(vec![]);
    let count = Arc::new(Mutex::new(0));
    let capture = Arc::clone(&count);
    let _bad = runner.events.on("x", Arc::new(|_| panic!("bad listener")));
    let _good = runner
        .events
        .on("x", Arc::new(move |_| *capture.lock().unwrap() += 1));
    runner.events.emit("x", &JsonValue::Null);
    assert_eq!(*count.lock().unwrap(), 1);
    runner.invalidate("reload");
    runner.events.emit("x", &JsonValue::Null);
    assert_eq!(*count.lock().unwrap(), 1);
}

#[tokio::test]
async fn rpc_requests_require_one_owner_and_an_active_runtime() {
    let mut a = extension("a", EventKind::AgentStart, none());
    a.rpc_handlers.insert(
        "echo".into(),
        Arc::new(|data| Box::pin(async move { Ok(data) })),
    );
    let mut b = extension("b", EventKind::AgentStart, none());
    b.rpc_handlers = a.rpc_handlers.clone();
    let duplicate = runner(vec![a.clone(), b]);
    assert_eq!(
        duplicate
            .handle_rpc_request("echo", JsonValue::Null)
            .await
            .unwrap_err()
            .message,
        "Multiple extension RPC request handlers registered: echo"
    );
    let one = runner(vec![a]);
    assert_eq!(
        one.handle_rpc_request(" echo ", JsonValue::Bool(true))
            .await
            .unwrap(),
        JsonValue::Bool(true)
    );
    assert!(one.handle_rpc_request(" ", JsonValue::Null).await.is_err());
    assert!(
        one.handle_rpc_request("missing", JsonValue::Null)
            .await
            .is_err()
    );
    one.invalidate("replaced");
    assert_eq!(
        one.handle_rpc_request("echo", JsonValue::Null)
            .await
            .unwrap_err()
            .message,
        "replaced"
    );
}
#[tokio::test]
async fn deferred_same_path_rpc_registration_keeps_load_time_handlers() {
    let mut runner = runner(vec![]);
    let scope = runner.runtime.registration_scope();
    let mut load = ExtensionApi::new(
        LoadedExtension::new("<builtin:omo>", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        scope.clone(),
    );
    load.rpc_handle(
        "memory_receipts",
        Arc::new(|_| Box::pin(async { Ok(JsonValue::String("receipts".into())) })),
    )
    .unwrap();
    scope.commit_registration().unwrap();
    Arc::make_mut(&mut runner.extensions).push(load.registered.clone());
    // Deferred SessionStart registrations: fresh `LoadedExtension`s under the same identity path.
    for name in ["omo.task.list", "omo.dag.status"] {
        let mut late = ExtensionApi::new(
            LoadedExtension::new("<builtin:omo>", "/tmp".into(), SourceInfo::default()),
            ExtensionSessionProfile::default(),
            EventBus::default(),
            scope.clone(),
        );
        let reply = JsonValue::String(name.into());
        late.rpc_handle(
            name,
            Arc::new(move |_| {
                let reply = reply.clone();
                Box::pin(async move { Ok(reply) })
            }),
        )
        .unwrap();
    }
    assert!(runner.has_rpc_handler("memory_receipts"));
    assert_eq!(
        runner
            .handle_rpc_request("memory_receipts", JsonValue::Null)
            .await
            .unwrap(),
        JsonValue::String("receipts".into())
    );
    for name in ["omo.task.list", "omo.dag.status"] {
        assert!(runner.has_rpc_handler(name));
        assert_eq!(
            runner
                .handle_rpc_request(name, JsonValue::Null)
                .await
                .unwrap(),
            JsonValue::String(name.into())
        );
    }
    // A late live registration of a load-time name is the same owner, not a second handler.
    let mut again = ExtensionApi::new(
        LoadedExtension::new("<builtin:omo>", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        scope.clone(),
    );
    again
        .rpc_handle(
            "memory_receipts",
            Arc::new(|_| Box::pin(async { Ok(JsonValue::String("live".into())) })),
        )
        .unwrap();
    assert_eq!(
        runner
            .handle_rpc_request("memory_receipts", JsonValue::Null)
            .await
            .unwrap(),
        JsonValue::String("live".into())
    );
    assert!(!runner.has_rpc_handler("memory_forget"));
}
#[test]
fn markdown_transformers_chain_in_extension_order() {
    let mut a = extension("a", EventKind::AgentStart, none());
    let mut b = extension("b", EventKind::AgentStart, none());
    a.markdown_transformer = Some(Arc::new(|text, _| format!("{text}A")));
    b.markdown_transformer = Some(Arc::new(|text, context| {
        format!("{text}{}", context.available_width)
    }));
    let context = MarkdownTransformContext {
        message_type: MarkdownMessageType::AssistantThinking,
        is_streaming: true,
        available_width: 80,
    };
    assert_eq!(
        runner(vec![a, b]).transform_markdown("base", &context),
        "baseA80"
    );
}
#[test]
fn shortcuts_normalize_case_and_last_extension_wins() {
    let mut a = extension("a", EventKind::AgentStart, none());
    let mut b = extension("b", EventKind::AgentStart, none());
    for (extension, key) in [(&mut a, "Ctrl+X"), (&mut b, "ctrl+x")] {
        extension.shortcuts.insert(
            key.into(),
            ExtensionShortcut {
                shortcut: key.into(),
                description: None,
                handler: Arc::new(|_| Box::pin(async { Ok(()) })),
                extension_path: extension.identity.path.clone(),
            },
        );
    }
    let shortcuts = runner(vec![a, b]).get_shortcuts();
    assert_eq!(shortcuts.len(), 1);
    assert_eq!(shortcuts["ctrl+x"].extension_path, "b");
}

#[derive(Default)]
struct SessionActions {
    active: Mutex<Vec<String>>,
    name: Mutex<Option<String>>,
    fast: Mutex<bool>,
    entries: Mutex<Vec<(String, Option<JsonValue>)>>,
}
impl ExtensionActions for SessionActions {
    fn send_message(
        &self,
        _: CustomMessage,
        _: SendMessageOptions,
    ) -> Result<(), ExtensionFailure> {
        Err("not used".into())
    }
    fn send_user_message(
        &self,
        _: UserMessageContent,
        _: SendUserMessageOptions,
    ) -> Result<(), ExtensionFailure> {
        Err("not used".into())
    }
    fn append_entry(&self, name: &str, data: Option<JsonValue>) -> Result<(), ExtensionFailure> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((name.into(), data));
        Ok(())
    }
    fn get_all_tools(&self) -> Result<Vec<ToolInfo>, ExtensionFailure> {
        Ok(vec![])
    }
}
impl ExtensionSessionActions for SessionActions {
    fn set_session_name(&self, name: &str) -> Result<(), ExtensionFailure> {
        *self
            .name
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(name.into());
        Ok(())
    }
    fn get_session_name(&self) -> Result<Option<String>, ExtensionFailure> {
        Ok(self
            .name
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone())
    }
    fn set_label(&self, _: &str, _: Option<&str>) -> Result<(), ExtensionFailure> {
        Err("not used".into())
    }
    fn execute_tool<'a>(
        &'a self,
        name: &'a str,
        _: JsonValue,
        _: ExecuteToolOptions,
    ) -> ExecuteToolFuture<'a> {
        Box::pin(async move {
            let active = self.get_active_tools().unwrap_or_default();
            Err(ExecuteToolError {
                code: ExecuteToolErrorCode::InactiveTool,
                tool_name: name.into(),
                message: "inactive".into(),
                active_tools: active,
            })
        })
    }
    fn get_active_tools(&self) -> Result<Vec<String>, ExtensionFailure> {
        Ok(self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone())
    }
    fn set_active_tools(&self, names: Vec<String>) -> Result<(), ExtensionFailure> {
        *self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = names;
        Ok(())
    }
    fn refresh_tools(&self) -> Result<(), ExtensionFailure> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(("refresh".into(), None));
        Ok(())
    }
    fn register_removed_tool_hint(&self, name: &str, hint: &str) -> Result<(), ExtensionFailure> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((name.into(), Some(JsonValue::String(hint.into()))));
        Ok(())
    }
    fn register_lazy_tool_activator(
        &self,
        activator: LazyToolActivator,
    ) -> Result<(), ExtensionFailure> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((
                "activator".into(),
                Some(JsonValue::Bool(activator("hidden"))),
            ));
        Ok(())
    }
    fn get_commands(&self) -> Result<Vec<SlashCommandInfo>, ExtensionFailure> {
        Ok(vec![])
    }
    fn set_model(&self, _: Model) -> ExtensionFuture<'_, bool> {
        Box::pin(async { Err("not used".into()) })
    }
    fn get_thinking_level(&self) -> Result<ThinkingLevel, ExtensionFailure> {
        Ok(ThinkingLevel::Low)
    }
    fn set_thinking_level(&self, _: ThinkingLevel) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn set_session_model(&self, _: Model) -> ExtensionFuture<'_, bool> {
        Box::pin(async { Err("not used".into()) })
    }
    fn set_session_thinking_level(&self, _: ThinkingLevel) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn set_session_fast_mode(&self, enabled: bool) -> Result<(), ExtensionFailure> {
        *self
            .fast
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = enabled;
        Ok(())
    }
    fn exec<'a>(
        &'a self,
        _: &'a str,
        _: &'a [String],
        _: &'a Path,
        _: ExecOptions,
    ) -> ExtensionFuture<'a, ExecResult> {
        Box::pin(async { Err("not used".into()) })
    }
}
#[tokio::test]
async fn bound_session_actions_forward_state_and_preserve_typed_tool_errors() {
    let actions = Arc::new(SessionActions::default());
    let runtime = ExtensionRuntime::default();
    let runner = ExtensionRunner::new(vec![], runtime.clone(), EventBus::default(), context());
    runner.bind_session_actions(actions.clone()).unwrap();
    let api = ExtensionApi::new(
        LoadedExtension::new("test", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        runtime,
    );
    api.set_session_name("new name").unwrap();
    assert_eq!(api.get_session_name().unwrap().as_deref(), Some("new name"));
    api.set_active_tools(vec!["read".into()]).unwrap();
    assert_eq!(api.get_active_tools().unwrap(), ["read"]);
    api.set_session_fast_mode(true).unwrap();
    assert!(*actions.fast.lock().unwrap());
    assert_eq!(api.get_thinking_level().unwrap(), ThinkingLevel::Low);
    let error = api
        .execute_tool("hidden", JsonValue::Null, ExecuteToolOptions::default())
        .await
        .unwrap_err();
    assert_eq!(error.code, ExecuteToolErrorCode::InactiveTool);
    assert_eq!(error.active_tools, ["read"]);
}

#[test]
fn runtime_registrations_forward_to_already_bound_session() {
    let actions = Arc::new(SessionActions::default());
    let runtime = ExtensionRuntime::default();
    runtime.bind_session_actions(actions.clone());
    let mut api = ExtensionApi::new(
        LoadedExtension::new("live", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        runtime,
    );
    api.register_lazy_tool_activator(Arc::new(|name| name == "hidden"));
    api.register_removed_tool_hint("old", "use new");
    api.register_tool(ToolDefinition::new(
        "new",
        "new",
        JsonValue::Object(Default::default()),
        Arc::new(|_| Box::pin(async { Ok(ToolResult::text("ok")) })),
    ));
    assert_eq!(
        *actions.entries.lock().unwrap(),
        vec![
            ("activator".into(), Some(JsonValue::Bool(true))),
            ("old".into(), Some(JsonValue::String("use new".into()))),
            ("refresh".into(), None)
        ]
    );
}
#[test]
fn native_loader_preserves_factory_identity_profile_and_order() {
    use maho_ext_host::loader::*;
    struct Register;
    impl Extension for Register {
        fn register(&self, api: &mut ExtensionApi) {
            assert_eq!(api.profile.session_kind, SessionKind::Worker);
            api.register_flag(
                "test",
                FlagType::String {
                    default: Some(api.registered.identity.path.clone()),
                },
                None,
            );
        }
    }
    let factories = ["first", "second"]
        .into_iter()
        .map(|path| NativeExtensionFactory {
            path: path.into(),
            source_info: SourceInfo::default(),
            extension: Box::new(Register),
        })
        .collect();
    let loaded = load_extensions(
        factories,
        Path::new("/tmp"),
        ExtensionSessionProfile {
            session_kind: SessionKind::Worker,
            ..Default::default()
        },
    );
    assert_eq!(
        loaded
            .extensions
            .iter()
            .map(|extension| extension.identity.path.as_str())
            .collect::<Vec<_>>(),
        ["first", "second"]
    );
    assert_eq!(
        loaded.runtime.get_flag("test"),
        Some(FlagValue::String("first".into()))
    );
    assert_eq!(
        loaded
            .errors
            .iter()
            .map(|error| (error.extension_path.as_str(), error.error.as_str()))
            .collect::<Vec<_>>(),
        [("second", "Flag \"--test\" conflicts with first")]
    );
}
#[test]
fn native_loader_reports_tool_conflicts_except_with_builtins() {
    use maho_ext_host::loader::*;
    struct Tool;
    impl Extension for Tool {
        fn register(&self, api: &mut ExtensionApi) {
            api.register_tool(ToolDefinition::new(
                "shared",
                "shared",
                JsonValue::Object(Default::default()),
                Arc::new(|_| Box::pin(async { Ok(ToolResult::text("ok")) })),
            ));
        }
    }
    let factories = ["<user:a>", "<user:b>", "<builtin:base>"]
        .into_iter()
        .map(|path| NativeExtensionFactory {
            path: path.into(),
            source_info: SourceInfo::default(),
            extension: Box::new(Tool),
        })
        .collect();
    let loaded = load_extensions(
        factories,
        Path::new("/tmp"),
        ExtensionSessionProfile::default(),
    );
    assert_eq!(
        loaded.extensions.len(),
        3,
        "conflicting extensions stay loaded"
    );
    assert_eq!(
        loaded
            .errors
            .iter()
            .map(|error| (error.extension_path.as_str(), error.error.as_str()))
            .collect::<Vec<_>>(),
        [("<user:b>", "Tool \"shared\" conflicts with <user:a>")]
    );
}
#[tokio::test]
async fn registered_tool_wrapper_supplies_context_and_reports_new_active_tools() {
    let actions = Arc::new(SessionActions::default());
    actions.set_active_tools(vec!["read".into()]).unwrap();
    let runtime = ExtensionRuntime::default();
    runtime.bind_session_actions(actions.clone());
    let captured = actions.clone();
    let definition = ToolDefinition::new(
        "activate",
        "activate",
        JsonValue::Object(Default::default()),
        Arc::new(move |call| {
            let actions = captured.clone();
            Box::pin(async move {
                assert_eq!(call.context.unwrap().cwd(), Path::new("/tmp"));
                actions
                    .set_active_tools(vec!["read".into(), "new".into()])
                    .unwrap_or_else(|error| panic!("{error}"));
                Ok(ToolResult::text("activated"))
            })
        }),
    );
    let tool = maho_ext_host::wrapper::wrap_registered_tool(
        RegisteredTool {
            definition,
            source_info: SourceInfo::default(),
        },
        runtime,
        Arc::new(|| Ok(context())),
        Arc::new(maho_ext_host::wrapper::InProcessRunDispatch),
        maho_ext_api::ToolPlacementInfo::default(),
    );
    let result = (tool.execute)("call".into(), JsonValue::Null, None, None).await;
    assert_eq!(result.added_tool_names, Some(vec!["new".into()]));
    assert_ne!(result.is_error, Some(true));
}

#[tokio::test]
async fn extension_executor_receives_full_context_and_preserves_agent_result_fields() {
    let runtime = ExtensionRuntime::default();
    runtime.bind_session_actions(Arc::new(SessionActions::default()));
    let mut api = ExtensionApi::new(
        LoadedExtension::new("fixture", "/tmp".into(), SourceInfo::default()),
        Default::default(),
        EventBus::default(),
        runtime.clone(),
    );
    let definition = ToolDefinition::new(
        "full",
        "full",
        JsonValue::Object(Default::default()),
        Arc::new(|_| Box::pin(async { panic!("legacy executor must not run") })),
    );
    api.register_tool_with_extension_context(
        definition,
        Arc::new(|id, params, signal, update, ctx| {
            Box::pin(async move {
                assert_eq!(id, "call");
                assert_eq!(params, JsonValue::Null);
                assert!(signal.is_none());
                assert!(ctx.is_idle());
                assert_eq!(ctx.cwd, std::path::PathBuf::from("/tmp"));
                if let Some(update) = update {
                    update(AgentToolResult::text("partial"));
                }
                let mut result = AgentToolResult::text("done");
                result.terminate = Some(true);
                result.added_tool_names = Some(vec!["custom".into()]);
                Ok(result)
            })
        }),
    )
    .unwrap();
    let tool = maho_ext_host::wrapper::wrap_registered_tool(
        api.registered.tools[0].clone(),
        runtime,
        Arc::new(|| Ok(context())),
        Arc::new(maho_ext_host::wrapper::InProcessRunDispatch),
        maho_ext_api::ToolPlacementInfo::default(),
    );
    let updates = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = updates.clone();
    let result = (tool.execute)(
        "call".into(),
        JsonValue::Null,
        None,
        Some(Arc::new(move |_| {
            observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        })),
    )
    .await;
    assert_eq!(result.terminate, Some(true));
    assert_eq!(result.added_tool_names, Some(vec!["custom".into()]));
    assert_eq!(updates.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn wrapper_deduplicates_existing_added_names_when_tools_are_activated() {
    let actions = Arc::new(SessionActions::default());
    actions.set_active_tools(vec!["read".into()]).unwrap();
    let runtime = ExtensionRuntime::default();
    runtime.bind_session_actions(actions.clone());
    let mut api = ExtensionApi::new(
        LoadedExtension::new("names", "/tmp".into(), SourceInfo::default()),
        Default::default(),
        EventBus::default(),
        runtime.clone(),
    );
    let definition = ToolDefinition::new(
        "names",
        "names",
        JsonValue::Object(Default::default()),
        Arc::new(|_| Box::pin(async { panic!("legacy executor must not run") })),
    );
    api.register_tool_with_extension_context(
        definition,
        Arc::new(move |_, _, _, _, _| {
            let actions = actions.clone();
            Box::pin(async move {
                actions.set_active_tools(vec!["read".into(), "new".into()])?;
                let mut result = AgentToolResult::text("done");
                result.added_tool_names =
                    Some(vec!["custom".into(), "custom".into(), "new".into()]);
                Ok(result)
            })
        }),
    )
    .unwrap();
    let tool = maho_ext_host::wrapper::wrap_registered_tool(
        api.registered.tools[0].clone(),
        runtime,
        Arc::new(|| Ok(context())),
        Arc::new(maho_ext_host::wrapper::InProcessRunDispatch),
        maho_ext_api::ToolPlacementInfo::default(),
    );
    let result = (tool.execute)("call".into(), JsonValue::Null, None, None).await;
    assert_eq!(
        result.added_tool_names,
        Some(vec!["custom".into(), "new".into()])
    );
}

#[tokio::test]
async fn retained_extension_executor_rejects_replaced_runtime() {
    let runtime = ExtensionRuntime::default();
    let mut api = ExtensionApi::new(
        LoadedExtension::new("retained", "/tmp".into(), SourceInfo::default()),
        Default::default(),
        EventBus::default(),
        runtime.clone(),
    );
    let definition = ToolDefinition::new(
        "full",
        "full",
        JsonValue::Object(Default::default()),
        Arc::new(|_| Box::pin(async { panic!("legacy executor must not run") })),
    );
    api.register_tool_with_extension_context(
        definition,
        Arc::new(|_, _, _, _, _| Box::pin(async { Ok(AgentToolResult::text("unexpected")) })),
    )
    .unwrap();
    let execute = runtime.extension_tool_executor("retained", "full").unwrap();
    runtime.invalidate("replaced");
    let ctx = context();
    let result = execute("call", JsonValue::Null, None, None, &ctx).await;
    assert_eq!(result.unwrap_err().message, "replaced");

    let runtime = ExtensionRuntime::default();
    let captured = runtime.clone();
    let mut api = ExtensionApi::new(
        LoadedExtension::new("during", "/tmp".into(), SourceInfo::default()),
        Default::default(),
        EventBus::default(),
        runtime.clone(),
    );
    let definition = ToolDefinition::new(
        "full",
        "full",
        JsonValue::Object(Default::default()),
        Arc::new(|_| Box::pin(async { panic!("legacy executor must not run") })),
    );
    api.register_tool_with_extension_context(
        definition,
        Arc::new(move |_, _, _, _, _| {
            let captured = captured.clone();
            Box::pin(async move {
                captured.invalidate("during execution");
                Ok(AgentToolResult::text("discarded"))
            })
        }),
    )
    .unwrap();
    let execute = runtime.extension_tool_executor("during", "full").unwrap();
    assert_eq!(
        execute("call", JsonValue::Null, None, None, &ctx)
            .await
            .unwrap_err()
            .message,
        "during execution"
    );
}

#[tokio::test]
async fn typed_tool_decodes_parameters_and_serializes_detail_updates() {
    let runtime = ExtensionRuntime::default();
    runtime.bind_session_actions(Arc::new(SessionActions::default()));
    let mut api = ExtensionApi::new(
        LoadedExtension::new("typed", "/tmp".into(), SourceInfo::default()),
        Default::default(),
        EventBus::default(),
        runtime.clone(),
    );
    let definition = ToolDefinition::new(
        "typed",
        "typed",
        JsonValue::Object(Default::default()),
        Arc::new(|_| Box::pin(async { panic!("legacy executor must not run") })),
    );
    api.register_typed_tool(
        definition,
        Arc::new(
            |_,
             params: BTreeMap<String, u64>,
             _,
             update: Option<TypedToolUpdateCallback<u64>>,
             _| {
                Box::pin(async move {
                    let value = params["value"];
                    let result = TypedAgentToolResult {
                        content: vec![ContentBlock::text("done")],
                        details: value,
                        usage: None,
                        nested_calls: None,
                        added_tool_names: None,
                        terminate: Some(true),
                        is_error: None,
                    };
                    if let Some(update) = update {
                        update(result.clone())?;
                    }
                    Ok(result)
                })
            },
        ),
    )
    .unwrap();
    let tool = maho_ext_host::wrapper::wrap_registered_tool(
        api.registered.tools[0].clone(),
        runtime,
        Arc::new(|| Ok(context())),
        Arc::new(maho_ext_host::wrapper::InProcessRunDispatch),
        maho_ext_api::ToolPlacementInfo::default(),
    );
    let updates = Arc::new(Mutex::new(Vec::new()));
    let observed = updates.clone();
    let params = JsonValue::Object(
        [("value".into(), JsonValue::from(7u64))]
            .into_iter()
            .collect(),
    );
    let result = (tool.execute)(
        "call".into(),
        params,
        None,
        Some(Arc::new(move |result| {
            observed.lock().unwrap().push(result.details)
        })),
    )
    .await;
    assert_eq!(result.details, JsonValue::from(7u64));
    assert_eq!(result.terminate, Some(true));
    assert_eq!(*updates.lock().unwrap(), vec![JsonValue::from(7u64)]);
    let result = (tool.execute)("invalid".into(), JsonValue::Null, None, None).await;
    assert_eq!(result.is_error, Some(true));
}

#[test]
fn static_runner_uses_one_based_identity_and_isolates_failed_factories() {
    struct Failed;
    impl Extension for Failed {
        fn register(&self, api: &mut ExtensionApi) {
            api.register_flag(
                "discarded",
                FlagType::Boolean {
                    default: Some(true),
                },
                None,
            );
            panic!("factory failed");
        }
    }
    struct Good;
    impl Extension for Good {
        fn register(&self, api: &mut ExtensionApi) {
            api.register_flag(
                "kept",
                FlagType::Boolean {
                    default: Some(true),
                },
                None,
            );
        }
    }
    let runner = ExtensionRunner::from_static(vec![Box::new(Failed), Box::new(Good)], context());
    assert_eq!(runner.extensions.len(), 1);
    assert_eq!(runner.extensions[0].identity.path, "<inline:2>");
    assert_eq!(runner.errors[0].extension_path, "<inline:1>");
    assert_eq!(runner.runtime.get_flag("discarded"), None);
    assert_eq!(
        runner.runtime.get_flag("kept"),
        Some(FlagValue::Boolean(true))
    );
}
#[test]
fn rpc_events_use_the_shared_channel_and_normalized_envelope() {
    let runtime = ExtensionRuntime::default();
    let events = EventBus::default();
    let captured = Arc::new(Mutex::new(None));
    let output = captured.clone();
    let _subscription = events.on(
        "senpi:extension-rpc-event",
        Arc::new(move |data| {
            *output
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(data.clone())
        }),
    );
    let mut api = ExtensionApi::new(
        LoadedExtension::new("test", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        events,
        runtime.clone(),
    );
    api.rpc_emit(" progress ", &JsonValue::Bool(true)).unwrap();
    let result = captured.lock().unwrap().clone().unwrap();
    assert_eq!(result["name"], JsonValue::String("progress".into()));
    assert_eq!(result["data"], JsonValue::Bool(true));
    assert!(api.rpc_emit(" ", &JsonValue::Null).is_err());
    api.rpc_handle(" echo ", Arc::new(|data| Box::pin(async move { Ok(data) })))
        .unwrap();
    assert!(
        api.rpc_handle("echo", Arc::new(|data| Box::pin(async move { Ok(data) })))
            .is_err()
    );
    runtime.invalidate("stale");
    assert!(api.rpc_emit("progress", &JsonValue::Null).is_err());
}

#[tokio::test]
async fn invocation_disposes_when_tool_execution_fails() {
    let disposed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let observed = disposed.clone();
    let runtime = ExtensionRuntime::default();
    runtime.bind_session_actions(Arc::new(SessionActions::default()));
    let definition = ToolDefinition::new(
        "fail",
        "fail",
        JsonValue::Object(Default::default()),
        Arc::new(|_| Box::pin(async { Err(ToolError::Message("failed".into())) })),
    );
    let factory = Arc::new(move |signal| {
        let mut ctx = context();
        ctx.signal = signal;
        let disposed = disposed.clone();
        Ok(maho_ext_host::wrapper::ToolInvocation::new(
            ctx,
            move || {
                disposed.store(true, std::sync::atomic::Ordering::SeqCst);
            },
        ))
    });
    let tool = maho_ext_host::wrapper::wrap_registered_tool_with_invocation(
        RegisteredTool {
            definition,
            source_info: SourceInfo::default(),
        },
        runtime,
        factory,
        Arc::new(maho_ext_host::wrapper::InProcessRunDispatch),
        maho_ext_api::ToolPlacementInfo::default(),
    );
    let result = (tool.execute)("call".into(), JsonValue::Null, None, None).await;
    assert_eq!(result.is_error, Some(true));
    assert!(observed.load(std::sync::atomic::Ordering::SeqCst));
}

#[tokio::test]
async fn failed_async_factory_rolls_back_flags_and_subscriptions() {
    use maho_ext_host::loader::*;
    let calls = Arc::new(Mutex::new(Vec::new()));
    let observed = calls.clone();
    let failed = NativeAsyncExtensionFactory {
        path: "failed".into(),
        source_info: SourceInfo::default(),
        factory: Arc::new(move |api| {
            let calls = calls.clone();
            Box::pin(async move {
                api.register_flag(
                    "owned",
                    FlagType::Boolean {
                        default: Some(true),
                    },
                    None,
                );
                let subscription = api.events.on(
                    "test",
                    Arc::new(move |_| calls.lock().unwrap().push("failed")),
                );
                std::mem::forget(subscription);
                Err("factory failed".into())
            })
        }),
    };
    let succeeding = NativeAsyncExtensionFactory {
        path: "good".into(),
        source_info: SourceInfo::default(),
        factory: Arc::new(|api| {
            Box::pin(async move {
                api.register_flag(
                    "owned",
                    FlagType::Boolean {
                        default: Some(false),
                    },
                    None,
                );
                Ok(())
            })
        }),
    };
    let loaded = load_extensions_async(
        vec![failed, succeeding],
        Path::new("/tmp"),
        ExtensionSessionProfile::default(),
    )
    .await;
    loaded.events.emit("test", &JsonValue::Null);
    assert!(observed.lock().unwrap().is_empty());
    assert_eq!(
        loaded.runtime.get_flag("owned"),
        Some(FlagValue::Boolean(false))
    );
    assert_eq!(loaded.extensions.len(), 1);
    assert_eq!(loaded.extensions[0].identity.path, "good");
    assert_eq!(loaded.errors[0].extension_path, "failed");
}

#[test]
fn protected_shortcut_is_rejected_and_extension_collision_is_reported() {
    let mut first = LoadedExtension::new("first", "/tmp".into(), SourceInfo::default());
    let mut second = LoadedExtension::new("second", "/tmp".into(), SourceInfo::default());
    for extension in [&mut first, &mut second] {
        for key in ["ctrl+c", "ctrl+x"] {
            extension.shortcuts.insert(
                key.into(),
                ExtensionShortcut {
                    shortcut: key.into(),
                    description: None,
                    handler: Arc::new(|_| Box::pin(async { Ok(()) })),
                    extension_path: extension.identity.path.clone(),
                },
            );
        }
    }
    let builtins = [(
        "ctrl+c".into(),
        BuiltinShortcut {
            keybinding: "interrupt".into(),
            restrict_override: true,
        },
    )]
    .into_iter()
    .collect();
    let (shortcuts, diagnostics) = runner(vec![first, second]).resolve_shortcuts(&builtins);
    assert!(!shortcuts.contains_key("ctrl+c"));
    assert_eq!(shortcuts["ctrl+x"].extension_path, "second");
    assert_eq!(diagnostics.len(), 3);
    assert_eq!(
        diagnostics
            .iter()
            .map(|diagnostic| diagnostic.path.as_str())
            .collect::<Vec<_>>(),
        ["first", "second", "second"]
    );
}

#[tokio::test]
async fn panicking_async_factory_is_isolated_and_rolls_back_registration() {
    use maho_ext_host::loader::*;
    let failed = NativeAsyncExtensionFactory {
        path: "panic".into(),
        source_info: SourceInfo::default(),
        factory: Arc::new(|api| {
            Box::pin(async move {
                api.register_flag(
                    "owned",
                    FlagType::Boolean {
                        default: Some(true),
                    },
                    None,
                );
                panic!("factory panic");
            })
        }),
    };
    let good = NativeAsyncExtensionFactory {
        path: "good".into(),
        source_info: SourceInfo::default(),
        factory: Arc::new(|api| {
            Box::pin(async move {
                api.register_flag(
                    "owned",
                    FlagType::Boolean {
                        default: Some(false),
                    },
                    None,
                );
                Ok(())
            })
        }),
    };
    let loaded = load_extensions_async(
        vec![failed, good],
        Path::new("/tmp"),
        ExtensionSessionProfile::default(),
    )
    .await;
    assert_eq!(
        loaded.runtime.get_flag("owned"),
        Some(FlagValue::Boolean(false))
    );
    assert_eq!(loaded.extensions.len(), 1);
    assert_eq!(loaded.errors.len(), 1);
    assert_eq!(loaded.errors[0].extension_path, "panic");
}

#[tokio::test]
async fn registration_failure_preserves_typed_factory_diagnostic() {
    use maho_ext_host::loader::*;
    let factory = NativeAsyncExtensionFactory {
        path: "invalid-mcp".into(),
        source_info: SourceInfo::default(),
        factory: Arc::new(|api| {
            Box::pin(async move {
                api.register_mcp_server("missing", McpServerDeclaration::default());
                Ok(())
            })
        }),
    };
    let loaded = load_extensions_async(
        vec![factory],
        Path::new("/tmp"),
        ExtensionSessionProfile::default(),
    )
    .await;
    assert!(loaded.extensions.is_empty());
    assert_eq!(loaded.errors.len(), 1);
    assert_eq!(loaded.errors[0].extension_path, "invalid-mcp");
    assert!(
        loaded.errors[0]
            .error
            .contains("mcpServers.missing.command")
    );
}

#[tokio::test]
async fn cancelling_pending_factory_invalidates_retained_capabilities() {
    use maho_ext_host::loader::*;
    let (started, received) = tokio::sync::oneshot::channel();
    let started = Arc::new(Mutex::new(Some(started)));
    let factory = NativeAsyncExtensionFactory {
        path: "pending".into(),
        source_info: SourceInfo::default(),
        factory: Arc::new(move |api| {
            assert!(
                started
                    .lock()
                    .unwrap()
                    .take()
                    .unwrap()
                    .send(api.runtime.clone())
                    .is_ok()
            );
            Box::pin(std::future::pending())
        }),
    };
    let loading = tokio::spawn(async move {
        load_extensions_async(
            vec![factory],
            Path::new("/tmp"),
            ExtensionSessionProfile::default(),
        )
        .await
    });
    let retained = received.await.unwrap();
    loading.abort();
    assert!(matches!(loading.await, Err(error) if error.is_cancelled()));
    assert!(retained.assert_active().is_err());
}

#[tokio::test]
async fn inline_factory_names_and_hidden_identities_preserve_load_order() {
    use maho_ext_host::loader::*;
    let factory: AsyncExtensionFactory = Arc::new(|_| Box::pin(async { Ok(()) }));
    let loaded = load_inline_extensions(
        vec![
            NativeInlineExtension {
                name: None,
                hidden: false,
                factory: factory.clone(),
            },
            NativeInlineExtension {
                name: Some("named".into()),
                hidden: true,
                factory,
            },
        ],
        Path::new("/tmp"),
        ExtensionSessionProfile::default(),
    )
    .await;
    assert_eq!(
        loaded
            .loaded
            .extensions
            .iter()
            .map(|extension| extension.identity.path.as_str())
            .collect::<Vec<_>>(),
        ["<inline:1>", "<inline:named>"]
    );
    assert_eq!(
        loaded.hidden_paths.into_iter().collect::<Vec<_>>(),
        ["<inline:named>"]
    );
}

#[tokio::test]
async fn provider_transform_rejects_result_after_runtime_invalidation() {
    let runtime = ExtensionRuntime::default();
    let captured = runtime.clone();
    let handler: ExtensionHandler = Arc::new(move |_, _| {
        let runtime = captured.clone();
        Box::pin(async move {
            runtime.invalidate("reloaded");
            Ok(EventResult::ProviderPayload(JsonValue::Bool(true)))
        })
    });
    let mut runner = ExtensionRunner::new(
        vec![extension(
            "invalidate",
            EventKind::BeforeProviderRequest,
            handler,
        )],
        runtime,
        EventBus::default(),
        context(),
    );
    let error = runner
        .emit_before_provider_request(JsonValue::Null, None)
        .await
        .unwrap_err();
    assert_eq!(error.message, "reloaded");
}

#[tokio::test]
async fn failed_factory_retained_runtime_is_stale_without_poisoning_successful_factory() {
    use maho_ext_host::loader::*;
    let retained = Arc::new(std::sync::Mutex::new(None));
    let captured = retained.clone();
    let failed: AsyncExtensionFactory = Arc::new(move |api| {
        *captured.lock().unwrap() = Some(api.runtime.clone());
        Box::pin(async { Err(ExtensionFailure::new("factory error")) })
    });
    let loaded = load_extensions_async(
        vec![
            NativeAsyncExtensionFactory {
                path: "failed".into(),
                source_info: SourceInfo::default(),
                factory: failed,
            },
            NativeAsyncExtensionFactory {
                path: "success".into(),
                source_info: SourceInfo::default(),
                factory: Arc::new(|_| Box::pin(async { Ok(()) })),
            },
        ],
        Path::new("/tmp"),
        ExtensionSessionProfile::default(),
    )
    .await;
    let failed_runtime = retained.lock().unwrap().take().unwrap();
    assert!(
        failed_runtime
            .register_provider(
                ProviderRegistration::Config {
                    name: "late".into(),
                    config: Box::default()
                },
                "failed"
            )
            .is_err()
    );
    assert!(loaded.runtime.assert_active().is_ok());
    assert_eq!(loaded.extensions.len(), 1);
    assert_eq!(loaded.extensions[0].identity.path, "success");
}

#[tokio::test]
async fn invocation_disposes_when_pending_execution_is_dropped() {
    let disposed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let observed = disposed.clone();
    let runtime = ExtensionRuntime::default();
    runtime.bind_session_actions(Arc::new(SessionActions::default()));
    let definition = ToolDefinition::new(
        "pending",
        "pending",
        JsonValue::Object(Default::default()),
        Arc::new(|_| Box::pin(std::future::pending())),
    );
    let factory = Arc::new(move |_| {
        let disposed = disposed.clone();
        Ok(maho_ext_host::wrapper::ToolInvocation::new(
            context(),
            move || {
                disposed.store(true, std::sync::atomic::Ordering::SeqCst);
            },
        ))
    });
    let tool = maho_ext_host::wrapper::wrap_registered_tool_with_invocation(
        RegisteredTool {
            definition,
            source_info: SourceInfo::default(),
        },
        runtime,
        factory,
        Arc::new(maho_ext_host::wrapper::InProcessRunDispatch),
        maho_ext_api::ToolPlacementInfo::default(),
    );
    let mut execution = (tool.execute)("call".into(), JsonValue::Null, None, None);
    std::future::poll_fn(|cx| {
        assert!(execution.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    drop(execution);
    assert!(observed.load(std::sync::atomic::Ordering::SeqCst));
}

type PrivateMonitorFixture = (String, JsonValue, Option<std::path::PathBuf>);
struct ContextActions {
    revision: std::sync::atomic::AtomicU64,
    aborted: Mutex<Option<AbortSource>>,
    monitor: Mutex<Option<PrivateMonitorFixture>>,
    activity: ActivityListeners,
}
type ActivityListeners = Arc<Mutex<Vec<(u64, UserActivityListener)>>>;
impl ExtensionSessionSettings for ContextActions {
    fn get_retry_fallback_settings(&self) -> RetryFallbackSettings {
        RetryFallbackSettings {
            model_fallback: false,
            chains: BTreeMap::new(),
            revert_policy: FallbackRevertPolicy::Never,
        }
    }
    fn set_fallback_chain<'a>(&'a self, _: &'a str, _: &'a [String]) -> ExtensionFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }
    fn remove_fallback_chain<'a>(&'a self, _: &'a str) -> ExtensionFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }
    fn set_model_fallback_enabled(&self, _: bool) -> ExtensionFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn set_fallback_revert_policy(&self, _: FallbackRevertPolicy) -> ExtensionFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn reload(&self) -> ExtensionFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn get_fallback_status(&self) -> Option<RetryFallbackStatus> {
        None
    }
}
impl ExtensionContextActions for ContextActions {
    fn on_user_activity(&self, listener: UserActivityListener) -> Option<UserActivityUnsubscribe> {
        static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.activity
            .lock()
            .expect("user activity listeners fixture")
            .push((id, listener));
        let activity = Arc::clone(&self.activity);
        Some(Box::new(move || {
            activity
                .lock()
                .expect("user activity listeners fixture")
                .retain(|(existing, _)| *existing != id)
        }))
    }
    fn set_approved_monitor_parent(
        &self,
        id: &str,
        input: &JsonValue,
        parent: &std::path::Path,
    ) -> Result<(), ExtensionFailure> {
        let mut guard = self.monitor.lock().expect("private monitor fixture");
        let Some((expected_id, expected_input, candidate)) = guard.as_mut() else {
            return Err("unsupported fixture".into());
        };
        if id != expected_id || input != expected_input {
            return Err("invocation mismatch".into());
        }
        *candidate = Some(parent.to_path_buf());
        Ok(())
    }
    fn take_approved_monitor_parent(
        &self,
        id: &str,
        input: &JsonValue,
    ) -> Result<Option<std::path::PathBuf>, ExtensionFailure> {
        let mut guard = self.monitor.lock().expect("private monitor fixture");
        let Some((expected_id, expected_input, _)) = guard.as_ref() else {
            return Err("unsupported fixture".into());
        };
        if id != expected_id || input != expected_input {
            return Err("invocation mismatch".into());
        }
        Ok(guard.take().expect("checked private invocation").2)
    }
    fn get_model(&self) -> Option<Model> {
        None
    }
    fn get_service_tier(&self) -> Option<ServiceTier> {
        Some(ServiceTier::Flex)
    }
    fn get_effective_service_tier(&self) -> Option<ServiceTier> {
        Some(
            if self.revision.load(std::sync::atomic::Ordering::SeqCst) > 1 {
                ServiceTier::Priority
            } else {
                ServiceTier::Flex
            },
        )
    }
    fn get_scoped_models(&self) -> Vec<ScopedModel> {
        vec![]
    }
    fn get_agent_dir(&self) -> std::path::PathBuf {
        "/fixture/agent".into()
    }
    fn is_idle(&self) -> bool {
        false
    }
    fn is_project_trusted(&self) -> bool {
        false
    }
    fn get_signal(&self) -> Option<AbortSignal> {
        None
    }
    fn get_steering_signal(&self) -> Option<AbortSignal> {
        Some(AbortSignal::default())
    }
    fn get_thinking_level(&self) -> Option<ThinkingLevel> {
        Some(ThinkingLevel::High)
    }
    fn abort(&self, source: Option<AbortSource>) {
        *self
            .aborted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = source;
    }
    fn has_pending_messages(&self) -> bool {
        true
    }
    fn request_reload(&self) -> ExtensionFuture<'_, ()> {
        Box::pin(async move {
            self.revision
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        })
    }
    fn is_compacting(&self) -> bool {
        true
    }
    fn check_reload_veto(&self) -> ExtensionFuture<'_, ReloadVetoDecision> {
        Box::pin(async {
            Ok(ReloadVetoDecision {
                cancelled: true,
                reason: Some("busy".into()),
            })
        })
    }
    fn shutdown(&self) {}
    fn get_context_usage(&self) -> Option<ContextUsage> {
        Some(ContextUsage {
            tokens: Some(100),
            context_window: 1000,
            percent: Some(10.0),
        })
    }
    fn get_compaction_settings(&self) -> CompactionSettings {
        CompactionSettings {
            enabled: true,
            reserve_tokens: 100,
            keep_recent_tokens: 200,
        }
    }
    fn get_resolved_compaction_settings(&self) -> Option<ResolvedCompactionSettings> {
        Some(ResolvedCompactionSettings {
            enabled: false,
            reserve_tokens: self.revision.load(std::sync::atomic::Ordering::SeqCst),
            keep_recent_tokens: 321,
            speculative_enabled: false,
            speculative_fraction: 0.42,
            speculative_cooldown_ms: 123.0,
            restoration_enabled: false,
            restoration_max_items: 4.0,
            restoration_max_tokens_per_item: 55.0,
            restoration_max_total_tokens: 66.0,
            restoration_context_ratio: 0.21,
            idle_compaction_enabled: false,
            grace_band_enabled: false,
            tool_admission_enabled: false,
            reminder_enabled: false,
            reserve_scaling_enabled: false,
            speculative_lead_tokens: Some(77.0),
            summarization_max_duration_ms: Some(888.0),
        })
    }
    fn get_prompt_cache_safe_wait_seconds(&self) -> Option<f64> {
        Some(30.0)
    }
    fn get_prompt_cache_goal_backstop_max_seconds(&self) -> f64 {
        60.0
    }
    fn get_prompt_cache_keep_alive_settings(&self) -> PromptCacheKeepAliveSettings {
        PromptCacheKeepAliveSettings {
            enabled: false,
            max_requests_per_session: 1,
            max_cost_usd_per_session: 0.1,
            margin_seconds: 5.0,
        }
    }
    fn get_look_at_settings(&self) -> LookAtSettings {
        LookAtSettings {
            enabled: true,
            models: None,
        }
    }
    fn get_ask_user_settings(&self) -> AskUserSettings {
        AskUserSettings {
            enabled: true,
            timeout_minutes: 30.0,
        }
    }
    fn get_image_settings(&self) -> ImageSettings {
        ImageSettings {
            auto_resize: true,
            block_images: false,
        }
    }
    fn session_settings(&self) -> &dyn ExtensionSessionSettings {
        self
    }
    fn compact(&self, _: CompactOptions) {}
    fn prepare_provider_request(
        &self,
        messages: Vec<AgentMessage>,
    ) -> ExtensionFuture<'_, ProviderRequestPreparation> {
        Box::pin(async move {
            Ok(ProviderRequestPreparation {
                messages,
                transform_payload: Arc::new(|payload| Box::pin(async move { Ok(payload) })),
                transform_headers: Arc::new(|headers| Box::pin(async move { Ok(headers) })),
            })
        })
    }
    fn begin_compaction(&self, _: BeginCompactionOptions) -> Option<AbortSignal> {
        Some(AbortSignal::default())
    }
    fn update_compaction(&self, options: UpdateCompactionOptions) {
        if options.signal.is_some_and(|signal| signal.is_aborted()) {
            self.revision
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
    fn end_compaction(&self, options: EndCompactionOptions) {
        if options.signal.is_some_and(|signal| signal.is_aborted()) {
            self.revision
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
    fn get_message_revision(&self) -> u64 {
        self.revision.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn apply_compaction(
        &self,
        _: CompactionResult,
        options: ApplyCompactionOptions,
    ) -> ExtensionFuture<'_, ApplyCompactionResult> {
        Box::pin(async move {
            Ok(
                if options.expected_revision == Some(self.get_message_revision()) {
                    ApplyCompactionResult::Applied
                } else {
                    ApplyCompactionResult::Stale
                },
            )
        })
    }
    fn get_system_prompt(&self) -> String {
        "live prompt".into()
    }
    fn get_system_prompt_options(&self) -> BuildSystemPromptOptions {
        BuildSystemPromptOptions::default()
    }
    fn get_loaded_hook_sources(&self) -> LoadedHookSources {
        LoadedHookSources {
            cwd: "/tmp".into(),
            agent_dir: "/fixture/agent".into(),
            global_hooks_path: "/global".into(),
            project_hooks_path: "/project".into(),
            global_settings_hooks: None,
            project_settings_hooks: None,
            global_hook_source_paths: vec![],
            project_hook_source_paths: vec![],
            pre_session_hook_source_paths: vec![],
            runtime_hook_source_paths: vec![],
        }
    }
    fn kernel_tools(&self) -> Option<&dyn ExtensionKernelTools> {
        None
    }
}
/// senpi runner.ts `onUserActivity`: a listener failure is reported through the runner's error
/// listeners instead of escaping into the host, and the subscription ends with the runtime.
#[test]
fn user_activity_listener_failures_are_reported_and_retirement_unsubscribes() {
    let actions = Arc::new(ContextActions {
        revision: std::sync::atomic::AtomicU64::new(0),
        aborted: Mutex::new(None),
        monitor: Mutex::new(None),
        activity: Default::default(),
    });
    let mut runner = runner(vec![]);
    let errors = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&errors);
    runner.on_error(Arc::new(move |error: &ExtensionError| {
        seen.lock().unwrap().push(error.clone())
    }));
    runner.bind_context_actions(actions.clone()).unwrap();
    let context = runner.create_context().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&calls);
    let _unsubscribe = context
        .on_user_activity(Arc::new(move |kind: UserActivityKind| {
            recorded.lock().unwrap().push(kind);
            panic!("listener failed");
        }))
        .unwrap()
        .expect("host reports activity");
    let deliver = |kind| {
        let listeners: Vec<_> = actions
            .activity
            .lock()
            .unwrap()
            .iter()
            .map(|(_, listener)| Arc::clone(listener))
            .collect();
        for listener in listeners {
            listener(kind);
        }
    };

    deliver(UserActivityKind::Draft);
    assert_eq!(*calls.lock().unwrap(), [UserActivityKind::Draft]);
    let reported = errors.lock().unwrap().clone();
    assert_eq!(reported.len(), 1);
    assert_eq!(reported[0].event, "user_activity");
    assert_eq!(reported[0].extension_path, RUNTIME_EXTENSION_PATH);
    assert_eq!(reported[0].error, "listener failed");

    // Retirement releases the host-side subscription, not just silences it.
    runner.invalidate("replaced");
    assert!(actions.activity.lock().unwrap().is_empty());
    deliver(UserActivityKind::Prompt);
    assert_eq!(calls.lock().unwrap().len(), 1);
}
#[tokio::test]
async fn context_binding_reads_live_host_state_and_rejects_after_invalidation() {
    let actions = Arc::new(ContextActions {
        revision: std::sync::atomic::AtomicU64::new(1),
        aborted: Mutex::new(None),
        monitor: Mutex::new(None),
        activity: Default::default(),
    });
    let mut runner = runner(vec![]);
    runner.bind_context_actions(actions.clone()).unwrap();
    let ctx = runner.create_context().unwrap();
    assert_eq!(ctx.agent_dir, std::path::PathBuf::from("/fixture/agent"));
    assert_eq!(ctx.effective_service_tier, Some(ServiceTier::Flex));
    assert_eq!(ctx.thinking_level, Some(ThinkingLevel::High));
    assert!(ctx.steering_signal.is_some());
    assert!(!ctx.is_idle());
    assert!(ctx.is_compacting());
    assert_eq!(ctx.get_system_prompt(), "live prompt");
    assert!(ctx.has_pending_messages().unwrap());
    assert!(ctx.check_reload_veto().await.unwrap().cancelled);
    ctx.abort(Some(AbortSource::User)).unwrap();
    assert_eq!(*actions.aborted.lock().unwrap(), Some(AbortSource::User));
    actions
        .revision
        .store(2, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(ctx.get_message_revision().unwrap(), 2);
    let result = ctx
        .apply_compaction(
            CompactionResult {
                summary: "summary".into(),
                first_kept_entry_id: "id".into(),
                tokens_before: 100,
                details: None,
            },
            ApplyCompactionOptions {
                reason: CompactionReason::Extension,
                expected_revision: Some(1),
                expected_warm_anchor: None,
                signal: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(result, ApplyCompactionResult::Stale);
    let settings = ctx.session_settings().unwrap();
    runner.invalidate("old context");
    assert_eq!(
        ctx.get_message_revision().unwrap_err().message,
        "old context"
    );
    assert!(ctx.abort(None).is_err());
    assert_eq!(
        settings
            .set_model_fallback_enabled(false)
            .await
            .unwrap_err()
            .message,
        "old context"
    );
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || settings.get_fallback_status()
        ))
        .is_err()
    );
    for access in [
        ExtensionContext::is_idle as fn(&ExtensionContext) -> bool,
        ExtensionContext::is_compacting,
        ExtensionContext::is_project_trusted,
    ] {
        let error =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| access(&ctx))).unwrap_err();
        assert_eq!(
            error.downcast_ref::<ExtensionFailure>().unwrap().message,
            "old context"
        );
    }
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ctx.get_system_prompt())).is_err()
    );
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || ctx.get_registered_mcp_servers()
        ))
        .is_err()
    );
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ctx
            .session_manager
            .get_entries()))
        .is_err()
    );
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ctx
            .session_manager
            .session_id()))
        .is_err()
    );
}

#[test]
fn retained_context_companions_read_live_tier_and_guard_capability_access() {
    let host = Arc::new(ContextActions {
        revision: std::sync::atomic::AtomicU64::new(1),
        aborted: Mutex::new(None),
        monitor: Mutex::new(None),
        activity: Default::default(),
    });
    let mut runner = runner(vec![]);
    runner.bind_context_actions(host.clone()).unwrap();
    let ctx = runner.create_context().unwrap();
    host.revision.store(2, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(ctx.current_service_tier().unwrap(), Some(ServiceTier::Flex));
    assert_eq!(
        ctx.current_effective_service_tier().unwrap(),
        Some(ServiceTier::Priority)
    );
    assert_eq!(ctx.current_model().unwrap(), None);
    assert!(ctx.current_steering_signal().unwrap().is_some());
    assert!(Arc::ptr_eq(
        &ctx.current_model_registry().unwrap(),
        &ctx.model_registry
    ));
    assert!(Arc::ptr_eq(&ctx.current_ui().unwrap(), &ctx.ui));
    runner.invalidate("retired invocation");
    assert!(ctx.current_model().is_err());
    assert!(ctx.current_service_tier().is_err());
    assert!(ctx.current_effective_service_tier().is_err());
    assert!(ctx.current_steering_signal().is_err());
    assert!(ctx.current_model_registry().is_err());
    assert!(ctx.current_ui().is_err());
}

#[test]
fn hand_built_context_effective_tier_falls_back_to_session_tier() {
    let mut ctx = context();
    ctx.service_tier = Some(ServiceTier::Flex);
    assert_eq!(
        ctx.current_effective_service_tier().unwrap(),
        Some(ServiceTier::Flex)
    );
    ctx.effective_service_tier = Some(ServiceTier::Priority);
    assert_eq!(
        ctx.current_effective_service_tier().unwrap(),
        Some(ServiceTier::Priority)
    );
}

#[test]
fn native_bus_retains_context_identity_and_registration_lifecycle() {
    struct Payload {
        context: ExtensionContext,
        request: Arc<QuestionRequest>,
    }
    let runtime = ExtensionRuntime::default();
    let mut bus = EventBus::default();
    bus.bind_runtime(runtime.clone());
    let scope = bus.registration_scope();
    let observed = Arc::new(Mutex::new(Vec::new()));
    let capture = observed.clone();
    let payload = Payload {
        context: context(),
        request: Arc::new(QuestionRequest {
            request_id: "native".into(),
            questions: Vec::new(),
            wait_for_answer: false,
            timeout_ms: 10,
        }),
    };
    let request = payload.request.clone();
    let registry = payload.context.model_registry.clone();
    let subscription = scope.on_native(
        "ask-user:asked",
        Arc::new(move |event: &Payload| {
            assert!(Arc::ptr_eq(&event.request, &request));
            assert!(Arc::ptr_eq(&event.context.model_registry, &registry));
            capture
                .lock()
                .unwrap()
                .push(event.request.request_id.clone());
        }),
    );
    bus.emit_native("ask-user:asked", &payload);
    bus.emit_native("ask-user:asked", &JsonValue::Null);
    assert_eq!(observed.lock().unwrap().as_slice(), ["native"]);
    scope.invalidate_registration();
    bus.emit_native("ask-user:asked", &payload);
    assert_eq!(observed.lock().unwrap().len(), 1);
    drop(subscription);
    let checkpoint = bus.registration_checkpoint();
    let capture = observed.clone();
    let subscription = bus.on_native(
        "ask-user:asked",
        Arc::new(move |_: &Payload| {
            capture.lock().unwrap().push("later".into());
        }),
    );
    bus.rollback_registration(checkpoint);
    bus.emit_native("ask-user:asked", &payload);
    assert_eq!(observed.lock().unwrap().len(), 1);
    drop(subscription);
    let capture = observed.clone();
    let subscription = bus.on_native(
        "ask-user:asked",
        Arc::new(move |_: &Payload| {
            capture.lock().unwrap().push("drop".into());
        }),
    );
    drop(subscription);
    bus.emit_native("ask-user:asked", &payload);
    assert_eq!(observed.lock().unwrap().len(), 1);
    let capture = observed.clone();
    let subscription = bus.on_native(
        "ask-user:asked",
        Arc::new(move |_: &Payload| {
            capture.lock().unwrap().push("clear".into());
        }),
    );
    bus.clear();
    bus.emit_native("ask-user:asked", &payload);
    assert_eq!(observed.lock().unwrap().len(), 1);
    drop(subscription);
    runtime.invalidate("retired native bus");
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || bus.emit_native("ask-user:asked", &payload)
        ))
        .is_err()
    );
}

#[tokio::test]
async fn before_agent_start_keeps_prompt_chaining_with_bound_live_context() {
    let actions = Arc::new(ContextActions {
        revision: std::sync::atomic::AtomicU64::new(1),
        aborted: Mutex::new(None),
        monitor: Mutex::new(None),
        activity: Default::default(),
    });
    let mut runner = runner(vec![
        extension("first", EventKind::BeforeAgentStart, prompt("1")),
        extension("second", EventKind::BeforeAgentStart, prompt("2")),
    ]);
    runner.bind_context_actions(actions).unwrap();
    assert_eq!(
        runner
            .emit_before_agent_start(before())
            .await
            .unwrap()
            .unwrap()
            .system_prompt
            .as_deref(),
        Some("base12")
    );
}

#[test]
fn compaction_signal_is_inherited_within_one_context_not_across_invocations() {
    let actions = Arc::new(ContextActions {
        revision: std::sync::atomic::AtomicU64::new(0),
        aborted: Mutex::new(None),
        monitor: Mutex::new(None),
        activity: Default::default(),
    });
    let mut runner = runner(vec![]);
    runner.bind_context_actions(actions.clone()).unwrap();
    let first = runner.create_context().unwrap();
    let second = runner.create_context().unwrap();
    first
        .begin_compaction(BeginCompactionOptions {
            reason: CompactionReason::Extension,
        })
        .unwrap()
        .unwrap()
        .abort();
    let update = || UpdateCompactionOptions {
        reason: CompactionReason::Extension,
        signal: None,
        delta: None,
        text: None,
    };
    first.update_compaction(update()).unwrap();
    second.update_compaction(update()).unwrap();
    first
        .end_compaction(EndCompactionOptions {
            reason: CompactionReason::Extension,
            signal: None,
            aborted: None,
            error_message: None,
        })
        .unwrap();
    assert_eq!(
        actions.revision.load(std::sync::atomic::Ordering::SeqCst),
        2
    );
}

struct KernelCapabilities(bool);
#[tokio::test]
async fn retained_kernel_capabilities_reject_stale_describe_and_invoke() {
    use maho_ext_host::kernel_tools_context::with_kernel_tools;
    let mut runner = runner(vec![]);
    runner
        .bind_context_actions(Arc::new(ContextActions {
            revision: std::sync::atomic::AtomicU64::new(0),
            aborted: Mutex::new(None),
            monitor: Mutex::new(None),
            activity: Default::default(),
        }))
        .unwrap();
    with_kernel_tools(Arc::new(KernelCapabilities(true)), async {
        let context = runner.create_context().unwrap();
        let tools = context.kernel_tools().unwrap().unwrap();
        runner.invalidate("replaced");
        assert_eq!(tools.describe(&[]).await.unwrap_err().message, "replaced");
        assert_eq!(
            tools
                .invoke(
                    KernelToolInvokeRequest {
                        name: "test".into(),
                        kernel_generation: 1,
                        definition_revision: 1,
                        args: JsonValue::Null,
                        call_id: "call".into()
                    },
                    Default::default()
                )
                .await
                .unwrap_err()
                .message,
            "replaced"
        );
    })
    .await;
}

#[tokio::test]
async fn retained_kernel_tools_invoke_scope_returns_false_on_invalidated_context() {
    use maho_ext_host::kernel_tools_context::with_kernel_tools;
    let mut runner = runner(vec![]);
    runner
        .bind_context_actions(Arc::new(ContextActions {
            revision: std::sync::atomic::AtomicU64::new(0),
            aborted: Mutex::new(None),
            monitor: Mutex::new(None),
            activity: Default::default(),
        }))
        .unwrap();
    with_kernel_tools(Arc::new(KernelCapabilities(true)), async {
        let context = runner.create_context().unwrap();
        let tools = context.kernel_tools().unwrap().unwrap();
        runner.invalidate("replaced");
        assert!(!tools.invoke_scope());
    })
    .await;
}

/// `invoke_scope` asks a yes/no question, so a retained context whose kernel-tools scope has
/// ended answers `false`. It used to `expect("bound kernel tools")` and panic the host instead.
#[tokio::test]
async fn retained_kernel_tools_invoke_scope_is_false_after_the_scope_ends() {
    use maho_ext_host::kernel_tools_context::{current_kernel_tools, with_kernel_tools};
    let mut runner = runner(vec![]);
    runner
        .bind_context_actions(Arc::new(ContextActions {
            revision: std::sync::atomic::AtomicU64::new(0),
            aborted: Mutex::new(None),
            monitor: Mutex::new(None),
            activity: Default::default(),
        }))
        .unwrap();
    let context = runner.create_context().unwrap();
    let tools = with_kernel_tools(Arc::new(KernelCapabilities(true)), async {
        context.kernel_tools().unwrap().unwrap()
    })
    .await;

    assert!(current_kernel_tools().is_none(), "the scope has ended");
    assert!(context.kernel_tools().unwrap().is_none());
    assert!(
        !tools.invoke_scope(),
        "an unbound retained context reports no invoke scope instead of panicking"
    );
}
impl ExtensionKernelTools for KernelCapabilities {
    fn invoke_scope(&self) -> bool {
        self.0
    }
    fn describe<'a>(&'a self, _: &'a [String]) -> ExtensionFuture<'a, JsonValue> {
        Box::pin(async { Ok(JsonValue::Null) })
    }
    fn invoke(
        &self,
        _: KernelToolInvokeRequest,
        _: KernelToolInvokeOptions,
    ) -> ExtensionFuture<'_, JsonValue> {
        Box::pin(async { Ok(JsonValue::Null) })
    }
}

struct GatedReloadActions {
    calls: Arc<std::sync::atomic::AtomicUsize>,
    scope_seen: Arc<Mutex<Option<bool>>>,
    started: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
}
impl ExtensionCommandContextActions for GatedReloadActions {
    fn wait_for_idle(&self) -> ExtensionFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn new_session(&self, _: NewSessionOptions) -> ExtensionFuture<'_, SessionNavigationResult> {
        Box::pin(async { Ok(SessionNavigationResult { cancelled: true }) })
    }
    fn fork<'a>(
        &'a self,
        _: &'a str,
        _: ForkOptions,
    ) -> ExtensionFuture<'a, SessionNavigationResult> {
        Box::pin(async { Ok(SessionNavigationResult { cancelled: false }) })
    }
    fn navigate_tree<'a>(
        &'a self,
        _: &'a str,
        _: ExtensionTreeNavigationOptions,
    ) -> ExtensionFuture<'a, SessionNavigationResult> {
        Box::pin(async { Ok(SessionNavigationResult { cancelled: false }) })
    }
    fn edit_assistant_message<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: EditMessageOptions,
    ) -> ExtensionFuture<'a, EditMessageResult> {
        Box::pin(async { Ok(EditMessageResult::default()) })
    }
    fn edit_user_message<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: EditMessageOptions,
    ) -> ExtensionFuture<'a, EditMessageResult> {
        Box::pin(async { Ok(EditMessageResult::default()) })
    }
    fn switch_session<'a>(
        &'a self,
        _: &'a str,
        _: SwitchSessionOptions,
    ) -> ExtensionFuture<'a, SessionNavigationResult> {
        Box::pin(async { Ok(SessionNavigationResult { cancelled: false }) })
    }
    fn reload(&self) -> ExtensionFuture<'_, ()> {
        let calls = Arc::clone(&self.calls);
        let scope_seen = Arc::clone(&self.scope_seen);
        let started = self
            .started
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let release = self
            .release
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        Box::pin(async move {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if let Some(started) = started {
                let _ = started.send(());
            }
            if let Some(release) = release {
                let _ = release.await;
            }
            *scope_seen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(maho_ai::node::provider_scope::active_provider_scope().is_some());
            Ok(())
        })
    }
}

#[tokio::test]
async fn pending_coalesced_reload_preserves_scope_and_rejects_closed_scope() {
    let runner = runner(vec![]);
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let actions = Arc::new(GatedReloadActions {
        calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        scope_seen: Arc::new(Mutex::new(None)),
        started: Mutex::new(Some(started_tx)),
        release: Mutex::new(Some(release_rx)),
    });
    let context = runner.create_command_context(actions.clone()).unwrap();
    let scope = maho_ai::node::provider_scope::ProviderScope::new();
    let reload_scope = scope.clone();
    let reload = tokio::spawn(async move {
        maho_ai::node::provider_scope::run_with_provider_scope_async(&reload_scope, async {
            context.reload().await
        })
        .await
        .unwrap()
        .unwrap();
    });
    tokio::time::timeout(std::time::Duration::from_secs(1), started_rx)
        .await
        .unwrap()
        .unwrap();
    release_tx.send(()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(1), reload)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(*actions.scope_seen.lock().unwrap(), Some(true));

    let (_closed_release_tx, closed_release_rx) = tokio::sync::oneshot::channel();
    let closed_actions = Arc::new(GatedReloadActions {
        calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        scope_seen: Arc::new(Mutex::new(None)),
        started: Mutex::new(None),
        release: Mutex::new(Some(closed_release_rx)),
    });
    let closed_context = runner
        .create_command_context(closed_actions.clone())
        .unwrap();
    let closed_scope = maho_ai::node::provider_scope::ProviderScope::new();
    let result =
        maho_ai::node::provider_scope::run_with_provider_scope_async(&closed_scope, async {
            std::future::poll_fn(|cx| {
                closed_scope.close();
                let mut reload = Box::pin(closed_context.reload());
                std::task::Poll::Ready(reload.as_mut().poll(cx))
            })
            .await
        })
        .await
        .unwrap();
    let std::task::Poll::Ready(result) = result else {
        panic!("closed scope must reject synchronously")
    };
    assert_eq!(
        result.unwrap_err().message,
        maho_ai::node::provider_scope::ProviderScopeError::Closed.to_string()
    );
    assert_eq!(
        closed_actions
            .calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );

    let (unscoped_started_tx, unscoped_started_rx) = tokio::sync::oneshot::channel();
    let (unscoped_release_tx, unscoped_release_rx) = tokio::sync::oneshot::channel();
    let unscoped_actions = Arc::new(GatedReloadActions {
        calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        scope_seen: Arc::new(Mutex::new(None)),
        started: Mutex::new(Some(unscoped_started_tx)),
        release: Mutex::new(Some(unscoped_release_rx)),
    });
    let unscoped_context = runner
        .create_command_context(unscoped_actions.clone())
        .unwrap();
    let unscoped_reload = tokio::spawn(async move {
        unscoped_context.reload().await.unwrap();
    });
    tokio::time::timeout(std::time::Duration::from_secs(1), unscoped_started_rx)
        .await
        .unwrap()
        .unwrap();
    unscoped_release_tx.send(()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(1), unscoped_reload)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(*unscoped_actions.scope_seen.lock().unwrap(), Some(false));
}

#[tokio::test]
async fn concurrent_context_reload_requests_share_one_host_operation() {
    let actions = Arc::new(ContextActions {
        revision: std::sync::atomic::AtomicU64::new(0),
        aborted: Mutex::new(None),
        monitor: Mutex::new(None),
        activity: Default::default(),
    });
    let mut runner = runner(vec![]);
    runner.bind_context_actions(actions.clone()).unwrap();
    let first = runner.create_context().unwrap();
    let second = runner.create_context().unwrap();
    let mut admitted = Box::pin(first.request_reload());
    assert!(matches!(
        admitted
            .as_mut()
            .poll(&mut std::task::Context::from_waker(std::task::Waker::noop())),
        std::task::Poll::Pending
    ));
    assert_eq!(
        actions.revision.load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    let (one, two) = tokio::join!(admitted, second.request_reload());
    one.unwrap();
    two.unwrap();
    assert_eq!(
        actions.revision.load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    first.request_reload().await.unwrap();
    assert_eq!(
        actions.revision.load(std::sync::atomic::Ordering::SeqCst),
        2
    );
}

#[tokio::test]
async fn nested_kernel_invocations_restore_outer_capability_scope() {
    use maho_ext_host::kernel_tools_context::*;
    let actions = Arc::new(ContextActions {
        revision: std::sync::atomic::AtomicU64::new(0),
        aborted: Mutex::new(None),
        monitor: Mutex::new(None),
        activity: Default::default(),
    });
    let mut runner = runner(vec![]);
    runner.bind_context_actions(actions).unwrap();
    let retained = runner.create_context().unwrap();
    with_kernel_tools(Arc::new(KernelCapabilities(true)), async {
        assert!(retained.kernel_tools().unwrap().unwrap().invoke_scope());
        assert!(
            runner
                .create_context()
                .unwrap()
                .kernel_tools()
                .unwrap()
                .unwrap()
                .invoke_scope()
        );
        with_kernel_tools(Arc::new(KernelCapabilities(false)), async {
            assert!(!retained.kernel_tools().unwrap().unwrap().invoke_scope());
            assert!(
                !runner
                    .create_context()
                    .unwrap()
                    .kernel_tools()
                    .unwrap()
                    .unwrap()
                    .invoke_scope()
            );
        })
        .await;
        assert!(current_kernel_tools().unwrap().invoke_scope());
    })
    .await;
    assert!(current_kernel_tools().is_none());
    assert!(retained.kernel_tools().unwrap().is_none());
    assert!(
        runner
            .create_context()
            .unwrap()
            .kernel_tools()
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn provider_request_metadata_reaches_handlers_while_payloads_chain() {
    let handler: ExtensionHandler = Arc::new(|event, _| {
        Box::pin(async move {
            let ExtensionEvent::BeforeProviderRequest {
                payload, headers, ..
            } = event
            else {
                panic!("wrong event")
            };
            assert_eq!(
                headers.as_ref().unwrap()["X-Fixture"].as_deref(),
                Some("request")
            );
            Ok(EventResult::ProviderPayload(JsonValue::String(format!(
                "{}:next",
                payload.as_str().unwrap()
            ))))
        })
    });
    let mut runner = runner(vec![extension(
        "metadata",
        EventKind::BeforeProviderRequest,
        handler,
    )]);
    let headers = [(String::from("X-Fixture"), Some(String::from("request")))]
        .into_iter()
        .collect();
    let result = runner
        .emit_before_provider_request_with_metadata(
            JsonValue::String("payload".into()),
            None,
            Some(headers),
            None,
        )
        .await
        .unwrap();
    assert_eq!(result, JsonValue::String("payload:next".into()));
}

#[tokio::test]
async fn prepared_provider_request_chains_local_transforms_and_rejects_stale_callbacks() {
    let payload: ExtensionHandler = Arc::new(|event, _| {
        Box::pin(async move {
            let ExtensionEvent::BeforeProviderRequest { payload, .. } = event else {
                panic!("payload event")
            };
            Ok(EventResult::ProviderPayload(JsonValue::String(format!(
                "{}:next",
                payload.as_str().unwrap()
            ))))
        })
    });
    let headers: ExtensionHandler = Arc::new(|event, _| {
        Box::pin(async move {
            let ExtensionEvent::BeforeProviderHeaders { headers } = event else {
                panic!("headers event")
            };
            headers.insert("X-Prepared".into(), Some("yes".into()));
            Ok(EventResult::None)
        })
    });
    let runner = runner(vec![
        extension("owner", EventKind::BeforeProviderRequest, payload.clone()),
        extension("other", EventKind::BeforeProviderRequest, payload),
        extension("headers", EventKind::BeforeProviderHeaders, headers),
    ]);
    let preparation = runner
        .prepare_provider_request(Vec::new(), Some("owner".into()))
        .await
        .unwrap();
    assert!(preparation.messages.is_empty());
    assert_eq!(
        (preparation.transform_payload)(JsonValue::String("base".into()))
            .await
            .unwrap(),
        JsonValue::String("base:next".into())
    );
    assert_eq!(
        (preparation.transform_headers)(BTreeMap::new())
            .await
            .unwrap()["X-Prepared"]
            .as_deref(),
        Some("yes")
    );
    runner.invalidate("reloaded");
    assert_eq!(
        (preparation.transform_payload)(JsonValue::Null)
            .await
            .unwrap_err()
            .message,
        "reloaded"
    );
    assert_eq!(
        (preparation.transform_headers)(BTreeMap::new())
            .await
            .unwrap_err()
            .message,
        "reloaded"
    );
}

#[tokio::test]
async fn handler_provider_preparation_excludes_its_owner_without_reentering_session_actions() {
    let outer: ExtensionHandler = Arc::new(|_, ctx| {
        Box::pin(async move {
            let request = ctx.prepare_provider_request(Vec::new()).await?;
            let payload = (request.transform_payload)(JsonValue::String("base".into())).await?;
            assert_eq!(payload, JsonValue::String("base:other".into()));
            Ok(EventResult::None)
        })
    });
    let owner_payload: ExtensionHandler =
        Arc::new(|_, _| Box::pin(async { panic!("owner must be excluded") }));
    let other_payload: ExtensionHandler = Arc::new(|event, _| {
        Box::pin(async move {
            let ExtensionEvent::BeforeProviderRequest { payload, .. } = event else {
                panic!("payload event")
            };
            Ok(EventResult::ProviderPayload(JsonValue::String(format!(
                "{}:other",
                payload.as_str().unwrap()
            ))))
        })
    });
    let mut owner = extension("owner", EventKind::AgentStart, outer);
    owner
        .handlers
        .insert(EventKind::BeforeProviderRequest, vec![owner_payload]);
    let mut runner = runner(vec![
        owner,
        extension("other", EventKind::BeforeProviderRequest, other_payload),
    ]);
    runner
        .bind_context_actions(Arc::new(ContextActions {
            revision: std::sync::atomic::AtomicU64::new(0),
            aborted: Mutex::new(None),
            monitor: Mutex::new(None),
            activity: Default::default(),
        }))
        .unwrap();
    runner.emit(ExtensionEvent::AgentStart).await.unwrap();
}

#[tokio::test]
async fn context_session_manager_identity_is_stable_across_dispatches() {
    let mut runner = runner(vec![extension("a", EventKind::BeforeAgentStart, none())]);
    runner
        .bind_context_actions(Arc::new(ContextActions {
            revision: std::sync::atomic::AtomicU64::new(0),
            aborted: Mutex::new(None),
            monitor: Mutex::new(None),
            activity: Default::default(),
        }))
        .unwrap();
    let first = runner.create_context().unwrap();
    let second = runner.create_context().unwrap();
    assert!(
        Arc::ptr_eq(&first.session_manager, &second.session_manager),
        "one stable ctx.session_manager per runner"
    );
    let excluded = runner.create_context_for_extension(Some("a")).unwrap();
    assert!(
        Arc::ptr_eq(&first.session_manager, &excluded.session_manager),
        "a per-dispatch provider exclusion must not change session_manager identity"
    );
}

#[tokio::test]
async fn cached_context_adapter_does_not_retain_the_runner_through_a_cycle() {
    let actions = Arc::new(ContextActions {
        revision: std::sync::atomic::AtomicU64::new(0),
        aborted: Mutex::new(None),
        monitor: Mutex::new(None),
        activity: Default::default(),
    });
    let observed = Arc::downgrade(&actions);
    let mut runner = runner(vec![extension("a", EventKind::BeforeAgentStart, none())]);
    runner.bind_context_actions(actions.clone()).unwrap();
    let context = runner.create_context().unwrap();
    assert!(
        context
            .session_manager
            .extension_context_actions()
            .is_some(),
        "the stable adapter is bound"
    );
    drop(context);
    drop(actions);
    drop(runner);
    assert!(
        observed.upgrade().is_none(),
        "the cached adapter must not keep the runner/runtime alive through a strong cache cycle"
    );
}

struct CommandActions(Mutex<Vec<String>>);
impl ExtensionCommandContextActions for CommandActions {
    fn wait_for_idle(&self) -> ExtensionFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn new_session(&self, _: NewSessionOptions) -> ExtensionFuture<'_, SessionNavigationResult> {
        Box::pin(async { Ok(SessionNavigationResult { cancelled: true }) })
    }
    fn fork<'a>(
        &'a self,
        _: &'a str,
        _: ForkOptions,
    ) -> ExtensionFuture<'a, SessionNavigationResult> {
        Box::pin(async { Ok(SessionNavigationResult { cancelled: false }) })
    }
    fn navigate_tree<'a>(
        &'a self,
        target: &'a str,
        _: ExtensionTreeNavigationOptions,
    ) -> ExtensionFuture<'a, SessionNavigationResult> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(target.into());
        Box::pin(async { Ok(SessionNavigationResult { cancelled: false }) })
    }
    fn edit_assistant_message<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: EditMessageOptions,
    ) -> ExtensionFuture<'a, EditMessageResult> {
        Box::pin(async {
            Ok(EditMessageResult {
                unchanged: Some(true),
                ..Default::default()
            })
        })
    }
    fn edit_user_message<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: EditMessageOptions,
    ) -> ExtensionFuture<'a, EditMessageResult> {
        Box::pin(async {
            Ok(EditMessageResult {
                entry_id: Some("edited".into()),
                ..Default::default()
            })
        })
    }
    fn switch_session<'a>(
        &'a self,
        _: &'a str,
        _: SwitchSessionOptions,
    ) -> ExtensionFuture<'a, SessionNavigationResult> {
        Box::pin(async { Ok(SessionNavigationResult { cancelled: false }) })
    }
    fn reload(&self) -> ExtensionFuture<'_, ()> {
        Box::pin(async move {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push("reload".into());
            Ok(())
        })
    }
}
#[tokio::test]
async fn command_reload_requests_share_the_same_pending_operation() {
    let runner = runner(vec![]);
    let actions = Arc::new(CommandActions(Mutex::new(vec![])));
    let first = runner.create_command_context(actions.clone()).unwrap();
    let second = runner.create_command_context(actions.clone()).unwrap();
    let (one, two) = tokio::join!(first.reload(), second.reload());
    one.unwrap();
    two.unwrap();
    assert_eq!(*actions.0.lock().unwrap(), ["reload"]);
    first.reload().await.unwrap();
    assert_eq!(*actions.0.lock().unwrap(), ["reload", "reload"]);
}
#[tokio::test]
async fn retained_command_actions_reject_stale_navigation_before_host_call() {
    let runner = runner(vec![]);
    let host = Arc::new(CommandActions(Mutex::new(vec![])));
    let context = runner.create_command_context(host.clone()).unwrap();
    let actions = context.actions.clone();
    runner.invalidate("replaced");
    assert_eq!(
        actions
            .navigate_tree("leaf", Default::default())
            .await
            .unwrap_err()
            .message,
        "replaced"
    );
    assert_eq!(actions.reload().await.unwrap_err().message, "replaced");
    assert!(host.0.lock().unwrap().is_empty());
}
#[tokio::test]
async fn replaced_session_callback_messages_reject_stale_context() {
    let runner = runner(vec![]);
    let context = ReplacedSessionContext {
        context: runner
            .create_command_context(Arc::new(CommandActions(Mutex::new(vec![]))))
            .unwrap(),
        message_actions: Arc::new(SessionActions {
            active: Mutex::new(vec![]),
            name: Mutex::new(None),
            fast: Mutex::new(false),
            entries: Mutex::new(vec![]),
        }),
    };
    runner.invalidate("replaced");
    assert_eq!(
        context
            .send_user_message(UserMessageContent::Text("late".into()), Default::default())
            .await
            .unwrap_err()
            .message,
        "replaced"
    );
    assert_eq!(
        context
            .send_message(
                CustomMessage {
                    custom_type: "late".into(),
                    content: vec![],
                    display: false,
                    details: None
                },
                Default::default()
            )
            .await
            .unwrap_err()
            .message,
        "replaced"
    );
}
#[tokio::test]
async fn late_registration_keeps_loaded_commands_coherent_for_catalog_dispatch_and_completions() {
    let runtime = ExtensionRuntime::default();
    let events = EventBus::default();
    let profile = ExtensionSessionProfile::default();
    let api_for = |runtime: &ExtensionRuntime, events: &EventBus| {
        ExtensionApi::new(
            LoadedExtension::new(
                "<builtin:omo>",
                "/tmp".into(),
                SourceInfo {
                    path: "<builtin:omo>".into(),
                    source: "builtin".into(),
                    ..Default::default()
                },
            ),
            profile.clone(),
            events.clone(),
            runtime.clone(),
        )
    };
    let invoked = Arc::new(Mutex::new(Vec::<String>::new()));
    let handler = |label: &'static str, invoked: &Arc<Mutex<Vec<String>>>| -> CommandHandler {
        let invoked = invoked.clone();
        Arc::new(move |_args: &str, _context: &ExtensionContext| {
            let invoked = invoked.clone();
            Box::pin(async move {
                invoked
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(label.to_owned());
                Ok(())
            })
        })
    };
    let context_handler =
        |label: &'static str, invoked: &Arc<Mutex<Vec<String>>>| -> CommandContextHandler {
            let invoked = invoked.clone();
            Arc::new(move |_args: &str, _context: &ExtensionCommandContext| {
                let invoked = invoked.clone();
                Box::pin(async move {
                    invoked
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(label.to_owned());
                    Ok(())
                })
            })
        };
    let completions = |label: &'static str| -> CommandArgumentCompletions {
        Arc::new(move |prefix: &str| {
            let prefix = prefix.to_owned();
            Box::pin(async move {
                Ok(Some(vec![AutocompleteItem {
                    value: prefix,
                    label: label.to_owned(),
                    description: None,
                }]))
            })
        })
    };

    // Load-time registration: `recompile` is untouched by the late publish, `reflect` is replaced.
    let mut loaded = api_for(&runtime, &events);
    loaded.register_command_with_completions(
        "recompile",
        Some("Recompile the memory block.".to_owned()),
        Some(String::new()),
        handler("loaded-recompile", &invoked),
        completions("loaded-recompile-completion"),
    );
    loaded.register_command_with_context_and_completions(
        "reflect",
        Some("Reflect.".to_owned()),
        Some(String::new()),
        context_handler("stale-loaded-context", &invoked),
        completions("stale-loaded-completion"),
    );
    let loaded = loaded.registered;

    // The task component's late registration for the same path.
    let mut late = api_for(&runtime, &events);
    late.register_command(
        "task",
        Some("Task command.".to_owned()),
        Some(String::new()),
        handler("late-task", &invoked),
    );
    late.register_command(
        "reflect",
        Some("Reflect.".to_owned()),
        Some(String::new()),
        handler("late-reflect", &invoked),
    );
    assert_eq!(
        runtime
            .live_commands("<builtin:omo>")
            .expect("the late publish landed")
            .0
            .len(),
        2,
        "the late publish replaced the whole live list"
    );

    let runner = ExtensionRunner::new(vec![loaded], runtime, events, context());
    let names: Vec<String> = runner
        .get_registered_commands()
        .into_iter()
        .map(|resolved| resolved.invocation_name)
        .collect();
    assert_eq!(
        names,
        ["recompile", "reflect", "task"],
        "the union keeps loaded order, replaces in place and appends the late name once"
    );

    let command_context = runner
        .create_command_context(Arc::new(CommandActions(Mutex::new(vec![]))))
        .expect("command context");
    runner
        .invoke_command("recompile", "", &command_context)
        .await
        .expect("the untouched loaded command dispatches");
    runner
        .invoke_command("task", "", &command_context)
        .await
        .expect("the late command dispatches");
    runner
        .invoke_command("reflect", "", &command_context)
        .await
        .expect("the replaced command dispatches");
    assert_eq!(
        *invoked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        ["loaded-recompile", "late-task", "late-reflect"],
        "both the untouched loaded command and the late command ran; the replaced name ran the late handler, never the stale loaded context handler"
    );

    let recompile = runner
        .get_command_argument_completions("recompile", "pre")
        .await
        .expect("completions resolve")
        .expect("the untouched loaded completions survive");
    assert_eq!(recompile[0].label, "loaded-recompile-completion");
    assert!(
        runner
            .get_command_argument_completions("reflect", "pre")
            .await
            .expect("completions resolve")
            .is_none(),
        "a late command registered without completions must not keep the loaded ones"
    );
}

#[tokio::test]
async fn legacy_command_replacement_removes_prior_context_handler() {
    let mut api = ExtensionApi::new(
        LoadedExtension::new("commands", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    api.register_command_with_context(
        "jump",
        None,
        None,
        Arc::new(|_, _| Box::pin(async { Err("old handler".into()) })),
    );
    let invoked = Arc::new(Mutex::new(false));
    let captured = invoked.clone();
    api.register_command(
        "jump",
        None,
        None,
        Arc::new(move |_, _| {
            let captured = captured.clone();
            Box::pin(async move {
                *captured.lock().unwrap() = true;
                Ok(())
            })
        }),
    );
    let runner = runner(vec![api.registered]);
    let context = runner
        .create_command_context(Arc::new(CommandActions(Mutex::new(vec![]))))
        .unwrap();
    runner.invoke_command("jump", "", &context).await.unwrap();
    assert!(*invoked.lock().unwrap());
}
#[tokio::test]
async fn retained_api_commands_reach_existing_runner_and_replace_context_handlers() {
    let mut runner = runner(vec![]);
    let scope = runner.runtime.registration_scope();
    let mut api = ExtensionApi::new(
        LoadedExtension::new("late-command", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        scope.clone(),
    );
    scope.commit_registration().unwrap();
    Arc::make_mut(&mut runner.extensions).push(api.registered.clone());
    runner
        .runtime
        .mcp_registry()
        .bind(vec![maho_ext_api::mcp_server_registry::McpRegistrar {
            path: api.registered.identity.path.clone(),
            declarations: api.registered.mcp_servers.clone(),
        }]);
    api.register_command_with_context(
        "late",
        None,
        None,
        Arc::new(|_, _| Box::pin(async { Err("context handler".into()) })),
    );
    api.register_filesystem_policy(FilesystemPolicy {
        check: Arc::new(|_| Box::pin(async { Ok(FilesystemPolicyDecision::Allow) })),
        denied_roots: Some(vec!["/late-root".into()]),
    });
    assert_eq!(
        runner.get_filesystem_policy_denied_roots(),
        vec![std::path::PathBuf::from("/late-root")]
    );
    api.register_command_with_completions(
        "complete",
        None,
        None,
        Arc::new(|_, _| Box::pin(async { Ok(()) })),
        Arc::new(|prefix| {
            Box::pin(async move {
                Ok(Some(vec![AutocompleteItem {
                    value: prefix.into(),
                    label: "choice".into(),
                    description: None,
                }]))
            })
        }),
    );
    assert_eq!(
        runner
            .get_command_argument_completions("complete", "prefix")
            .await
            .unwrap()
            .unwrap()[0]
            .value,
        "prefix"
    );
    api.register_command(
        "complete",
        None,
        None,
        Arc::new(|_, _| Box::pin(async { Ok(()) })),
    );
    assert!(
        runner
            .get_command_argument_completions("complete", "prefix")
            .await
            .unwrap()
            .is_none()
    );
    api.register_shortcut(
        "CTRL+K",
        Some("late shortcut".into()),
        Arc::new(|_| Box::pin(async { Ok(()) })),
    );
    assert_eq!(
        runner.get_shortcuts()["ctrl+k"].description.as_deref(),
        Some("late shortcut")
    );
    assert!(
        runner
            .resolve_shortcuts(&Default::default())
            .0
            .contains_key("ctrl+k")
    );
    api.register_markdown_transformer(Arc::new(|text, _| format!("late:{text}")));
    assert_eq!(
        runner.transform_markdown(
            "input",
            &MarkdownTransformContext {
                message_type: MarkdownMessageType::User,
                is_streaming: false,
                available_width: 80
            }
        ),
        "late:input"
    );
    api.rpc_handle("late", Arc::new(|data| Box::pin(async move { Ok(data) })))
        .unwrap();
    assert_eq!(
        runner
            .handle_rpc_request("late", JsonValue::Bool(true))
            .await
            .unwrap(),
        JsonValue::Bool(true)
    );
    api.register_flag(
        "late",
        FlagType::Boolean {
            default: Some(true),
        },
        Some("late flag".into()),
    );
    assert_eq!(
        runner.get_flags()["late"].description.as_deref(),
        Some("late flag")
    );
    api.register_tool_with_renderers(
        ToolDefinition::new(
            "late_tool",
            "late tool",
            JsonValue::Object(Default::default()),
            Arc::new(|_| Box::pin(async { Ok(ToolResult::text("done")) })),
        ),
        ToolRenderers::<usize, String> {
            render_call: None,
            render_result: None,
        },
    )
    .unwrap();
    assert!(
        runner
            .get_all_registered_tools()
            .iter()
            .any(|tool| tool.definition.name == "late_tool")
    );
    assert_eq!(
        runner
            .get_tool_definition_owned("late_tool")
            .unwrap()
            .description,
        "late tool"
    );
    assert!(
        runner
            .get_tool_renderers::<usize, String>("late_tool")
            .is_some()
    );
    api.register_tool(ToolDefinition::new(
        "late_tool",
        "replacement",
        JsonValue::Object(Default::default()),
        Arc::new(|_| Box::pin(async { Ok(ToolResult::text("done")) })),
    ));
    assert!(
        runner
            .get_tool_renderers::<usize, String>("late_tool")
            .is_none()
    );
    api.register_mcp_server(
        "late",
        McpServerDeclaration {
            command: Some("late-command".into()),
            ..Default::default()
        },
    );
    assert_eq!(
        runner.get_registered_mcp_servers()[0]
            .config
            .command
            .as_deref(),
        Some("late-command")
    );
    assert_eq!(
        runner.create_context().unwrap().registered_mcp_servers[0].name,
        "late"
    );
    let message_renderer: MessageRenderer = Arc::new(|_, _, _| None);
    api.register_message_renderer("late", message_renderer.clone());
    assert!(Arc::ptr_eq(
        &runner.get_message_renderer_owned("late").unwrap(),
        &message_renderer
    ));
    let entry_renderer: EntryRenderer = Arc::new(|_, _, _| None);
    api.register_entry_renderer(
        "late",
        entry_renderer.clone(),
        EntryRendererOptions::default(),
    );
    let (registered_renderer, options) = runner.get_entry_renderer_owned("late").unwrap();
    assert!(Arc::ptr_eq(&registered_renderer, &entry_renderer));
    assert!(options.is_some());
    api.register_entry_renderer_optional("late", entry_renderer.clone(), None);
    let (registered_renderer, options) = runner.get_entry_renderer_owned("late").unwrap();
    assert!(Arc::ptr_eq(&registered_renderer, &entry_renderer));
    assert!(options.is_none());
    let context = runner
        .create_command_context(Arc::new(CommandActions(Mutex::new(vec![]))))
        .unwrap();
    assert!(runner.get_command("late").is_some());
    assert_eq!(
        runner
            .invoke_command("late", "", &context)
            .await
            .unwrap_err()
            .message,
        "context handler"
    );
    api.register_command(
        "late",
        None,
        None,
        Arc::new(|_, _| Box::pin(async { Ok(()) })),
    );
    runner.invoke_command("late", "", &context).await.unwrap();
    assert_eq!(runner.get_registered_commands().len(), 2);
}

#[tokio::test]
async fn command_invocation_uses_command_capable_context_without_changing_legacy_handlers() {
    let mut api = ExtensionApi::new(
        LoadedExtension::new("commands", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    api.register_command_with_context(
        "jump",
        None,
        None,
        Arc::new(|args, ctx| {
            Box::pin(async move {
                ctx.navigate_tree(args, ExtensionTreeNavigationOptions::default())
                    .await?;
                Ok(())
            })
        }),
    );
    let runner = runner(vec![api.registered]);
    let actions = Arc::new(CommandActions(Mutex::new(vec![])));
    let ctx = runner.create_command_context(actions.clone()).unwrap();
    runner.invoke_command("jump", "leaf", &ctx).await.unwrap();
    assert_eq!(*actions.0.lock().unwrap(), ["leaf"]);
    assert!(
        ctx.new_session(NewSessionOptions::default())
            .await
            .unwrap()
            .cancelled
    );
    assert!(
        !ctx.fork("entry", ForkOptions::default())
            .await
            .unwrap()
            .cancelled
    );
    assert_eq!(
        ctx.edit_assistant_message("entry", "text", EditMessageOptions::default())
            .await
            .unwrap()
            .unchanged,
        Some(true)
    );
    assert_eq!(
        ctx.edit_user_message("entry", "text", EditMessageOptions::default())
            .await
            .unwrap()
            .entry_id
            .as_deref(),
        Some("edited")
    );
    ctx.switch_session("next", SwitchSessionOptions::default())
        .await
        .unwrap();
    ctx.reload().await.unwrap();
    ctx.wait_for_idle().await.unwrap();
    assert!(runner.invoke_command("missing", "", &ctx).await.is_err());
    runner.invalidate("replaced command context");
    assert_eq!(
        ctx.navigate_tree("old leaf", ExtensionTreeNavigationOptions::default())
            .await
            .unwrap_err()
            .message,
        "replaced command context"
    );
    assert_eq!(*actions.0.lock().unwrap(), ["leaf", "reload"]);
}
#[test]
fn public_catalog_getters_observe_retained_api_replacements() {
    let runtime = ExtensionRuntime::default();
    let scope = runtime.registration_scope();
    let mut api = ExtensionApi::new(
        LoadedExtension::new("catalog", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        scope.clone(),
    );
    let tool = |description: &str| {
        ToolDefinition::new(
            "live",
            description,
            JsonValue::Object(Default::default()),
            Arc::new(|_| Box::pin(async { Ok(ToolResult::text("ok")) })),
        )
    };
    api.register_tool(tool("original"));
    scope.commit_registration().unwrap();
    let runner = ExtensionRunner::new(
        vec![api.registered.clone()],
        runtime,
        EventBus::default(),
        context(),
    );
    api.register_tool(tool("replacement"));
    assert_eq!(
        runner.get_tool_definition("live").unwrap().description,
        "replacement"
    );
    let message: MessageRenderer = Arc::new(|_, _, _| None);
    api.register_message_renderer("live", message.clone());
    assert!(Arc::ptr_eq(
        &runner.get_message_renderer("live").unwrap(),
        &message
    ));
    let entry: EntryRenderer = Arc::new(|_, _, _| None);
    api.register_entry_renderer(
        "live",
        entry.clone(),
        EntryRendererOptions {
            replaces: Some(Arc::new(|_, _| true)),
        },
    );
    assert!(Arc::ptr_eq(
        &runner.get_entry_renderer("live").unwrap(),
        &entry
    ));
    assert!(
        runner
            .get_entry_renderer_options("live")
            .unwrap()
            .replaces
            .is_some()
    );
    api.register_entry_renderer_optional("live", entry, None);
    assert!(runner.get_entry_renderer_options("live").is_none());
}

#[test]
fn retained_context_observes_live_mcp_declarations() {
    let mut runner = runner(vec![]);
    let scope = runner.runtime.registration_scope();
    let mut api = ExtensionApi::new(
        LoadedExtension::new("mcp", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        scope.clone(),
    );
    scope.commit_registration().unwrap();
    Arc::make_mut(&mut runner.extensions).push(api.registered.clone());
    runner
        .runtime
        .mcp_registry()
        .bind(vec![maho_ext_api::mcp_server_registry::McpRegistrar {
            path: api.registered.identity.path.clone(),
            declarations: api.registered.mcp_servers.clone(),
        }]);
    runner
        .bind_context_actions(Arc::new(ContextActions {
            revision: std::sync::atomic::AtomicU64::new(0),
            aborted: Mutex::new(None),
            monitor: Mutex::new(None),
            activity: Default::default(),
        }))
        .unwrap();
    let retained = runner.create_context().unwrap();
    api.register_mcp_server(
        "live",
        McpServerDeclaration {
            command: Some("first".into()),
            ..Default::default()
        },
    );
    assert_eq!(
        retained.get_registered_mcp_servers()[0]
            .config
            .command
            .as_deref(),
        Some("first")
    );
    api.register_mcp_server(
        "live",
        McpServerDeclaration {
            command: Some("replacement".into()),
            ..Default::default()
        },
    );
    assert_eq!(
        retained.get_registered_mcp_servers()[0]
            .config
            .command
            .as_deref(),
        Some("replacement")
    );
    runner.invalidate("retired mcp context");
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || retained.get_registered_mcp_servers()
        ))
        .is_err()
    );
}

#[test]
fn retained_context_forwards_complete_resolved_settings_without_snapshotting() {
    let host = Arc::new(ContextActions {
        revision: std::sync::atomic::AtomicU64::new(23),
        aborted: Mutex::new(None),
        monitor: Mutex::new(None),
        activity: Default::default(),
    });
    let mut runner = runner(vec![]);
    runner.bind_context_actions(host.clone()).unwrap();
    let retained = runner.create_context().unwrap();
    assert_eq!(
        retained.get_resolved_compaction_settings().unwrap(),
        host.get_resolved_compaction_settings()
    );
    host.revision.store(45, std::sync::atomic::Ordering::SeqCst);
    let settings = retained
        .get_resolved_compaction_settings()
        .unwrap()
        .unwrap();
    assert_eq!(settings.reserve_tokens, 45);
    assert_eq!(Some(settings), host.get_resolved_compaction_settings());
    runner.invalidate("settings generation retired");
    assert_eq!(
        retained
            .get_resolved_compaction_settings()
            .unwrap_err()
            .message,
        "settings generation retired"
    );
}

#[tokio::test]
async fn command_invocation_rejects_completion_after_invalidation() {
    let runtime = ExtensionRuntime::default();
    let (started, received) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel();
    let started = Arc::new(Mutex::new(Some(started)));
    let released = Arc::new(Mutex::new(Some(released)));
    let mut api = ExtensionApi::new(
        LoadedExtension::new("command", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        runtime.clone(),
    );
    api.register_command(
        "pending",
        None,
        None,
        Arc::new(move |_, _| {
            let started = started.lock().unwrap().take().unwrap();
            let released = released.lock().unwrap().take().unwrap();
            Box::pin(async move {
                started.send(()).unwrap();
                released.await.unwrap();
                Ok(())
            })
        }),
    );
    let runner = ExtensionRunner::new(
        vec![api.registered],
        runtime,
        EventBus::default(),
        context(),
    );
    let command_context = runner
        .create_command_context(Arc::new(CommandActions(Mutex::new(vec![]))))
        .unwrap();
    let invocation_runner = runner.clone();
    let invocation = tokio::spawn(async move {
        invocation_runner
            .invoke_command("pending", "", &command_context)
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), received)
        .await
        .unwrap()
        .unwrap();
    runner.invalidate("replaced during command");
    release.send(()).unwrap();
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), invocation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.unwrap_err().message, "replaced during command");
}

#[tokio::test]
async fn command_owned_navigation_allows_completion_but_not_stale_context_access() {
    for access_stale_context in [false, true] {
        let runtime = ExtensionRuntime::default();
        let retired = runtime.clone();
        let mut api = ExtensionApi::new(
            LoadedExtension::new("navigation", "/tmp".into(), SourceInfo::default()),
            ExtensionSessionProfile::default(),
            EventBus::default(),
            runtime.clone(),
        );
        api.register_command_with_context(
            "jump",
            None,
            None,
            Arc::new(move |_, ctx| {
                let retired = retired.clone();
                Box::pin(async move {
                    ctx.fork("entry", ForkOptions::default()).await?;
                    retired.invalidate("navigation retired this context");
                    if access_stale_context {
                        ctx.wait_for_idle().await?;
                    }
                    Ok(())
                })
            }),
        );
        let runner = ExtensionRunner::new(
            vec![api.registered],
            runtime,
            EventBus::default(),
            context(),
        );
        let ctx = runner
            .create_command_context(Arc::new(CommandActions(Mutex::new(vec![]))))
            .unwrap();
        let result = runner.invoke_command("jump", "", &ctx).await;
        assert_eq!(result.is_err(), access_stale_context);
        assert!(ctx.runtime.assert_active().is_err());
    }
}

#[tokio::test]
async fn cancelled_navigation_does_not_accept_an_unrelated_invalidation() {
    let runtime = ExtensionRuntime::default();
    let retired = runtime.clone();
    let mut api = ExtensionApi::new(
        LoadedExtension::new("cancelled", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        runtime.clone(),
    );
    api.register_command_with_context(
        "jump",
        None,
        None,
        Arc::new(move |_, ctx| {
            let retired = retired.clone();
            Box::pin(async move {
                assert!(
                    ctx.new_session(NewSessionOptions::default())
                        .await?
                        .cancelled
                );
                retired.invalidate("unrelated replacement");
                Ok(())
            })
        }),
    );
    let runner = ExtensionRunner::new(
        vec![api.registered],
        runtime,
        EventBus::default(),
        context(),
    );
    let ctx = runner
        .create_command_context(Arc::new(CommandActions(Mutex::new(vec![]))))
        .unwrap();
    assert_eq!(
        runner
            .invoke_command("jump", "", &ctx)
            .await
            .unwrap_err()
            .message,
        "unrelated replacement"
    );
}

#[tokio::test]
async fn command_reload_completes_through_the_invocation_wrapper() {
    let mut api = ExtensionApi::new(
        LoadedExtension::new("reload", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    api.register_command_with_context(
        "refresh",
        None,
        None,
        Arc::new(|_, ctx| Box::pin(async move { ctx.reload().await })),
    );
    let runner = runner(vec![api.registered]);
    let actions = Arc::new(CommandActions(Mutex::new(vec![])));
    let ctx = runner.create_command_context(actions.clone()).unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        runner.invoke_command("refresh", "", &ctx),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(*actions.0.lock().unwrap(), ["reload"]);
}
#[tokio::test]
async fn question_without_ui_returns_unavailable_and_preserves_unanswered_ids() {
    let ctx = context();
    let response = ctx
        .ui
        .question(
            QuestionRequest {
                request_id: "request".into(),
                questions: vec![Question {
                    id: "choice".into(),
                    header: "Choice".into(),
                    question: "Select".into(),
                    options: vec![],
                    multi_select: false,
                }],
                wait_for_answer: false,
                timeout_ms: 1000,
            },
            QuestionOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(response.status, QuestionStatus::Unavailable);
    assert_eq!(response.unanswered, ["choice"]);
    assert!(ctx.ui.editor("Edit", None).await.is_err());
    assert!(ctx.ui.set_working_visible(false).is_err());
}

#[test]
fn monitor_forwarding_keeps_private_host_state_and_rejects_mismatched_calls() {
    let input = serde_json::json!({"path":"watched", "approvedParent":"/forged"});
    let host = Arc::new(ContextActions {
        revision: std::sync::atomic::AtomicU64::new(0),
        aborted: Mutex::new(None),
        monitor: Mutex::new(Some(("call".into(), input.clone(), None))),
        activity: Default::default(),
    });
    let mut runner = runner(vec![]);
    runner.bind_context_actions(host.clone()).unwrap();
    let first = runner.create_context().unwrap();
    let second = runner.create_context().unwrap();
    assert!(
        first
            .set_approved_monitor_parent("different", &input, std::path::Path::new("/trusted"))
            .is_err()
    );
    first
        .set_approved_monitor_parent("call", &input, std::path::Path::new("/trusted"))
        .unwrap();
    assert_eq!(
        host.monitor.lock().unwrap().as_ref().unwrap().2.as_deref(),
        Some(std::path::Path::new("/trusted"))
    );
    assert!(
        second
            .take_approved_monitor_parent("call", &JsonValue::Null)
            .is_err()
    );
    assert_eq!(
        second
            .take_approved_monitor_parent("call", &input)
            .unwrap()
            .as_deref(),
        Some(std::path::Path::new("/trusted"))
    );
    assert!(host.monitor.lock().unwrap().is_none());
    assert!(first.take_approved_monitor_parent("call", &input).is_err());
}

#[test]
fn forged_monitor_json_never_supplies_private_parent_and_stale_context_cannot_mutate() {
    let input = serde_json::json!({"path":"watched", "approvedParent":"/forged"});
    let host = Arc::new(ContextActions {
        revision: std::sync::atomic::AtomicU64::new(0),
        aborted: Mutex::new(None),
        monitor: Mutex::new(Some(("call".into(), input.clone(), None))),
        activity: Default::default(),
    });
    let mut runner = runner(vec![]);
    runner.bind_context_actions(host.clone()).unwrap();
    let ctx = runner.create_context().unwrap();
    assert_eq!(
        ctx.take_approved_monitor_parent("call", &input).unwrap(),
        None
    );
    *host.monitor.lock().unwrap() = Some(("call".into(), input.clone(), None));
    let retained = ctx.actions().unwrap();
    runner.invalidate("retired");
    assert!(
        retained
            .set_approved_monitor_parent("call", &input, std::path::Path::new("/trusted"))
            .is_err()
    );
    assert!(
        retained
            .take_approved_monitor_parent("call", &input)
            .is_err()
    );
    assert!(host.monitor.lock().unwrap().as_ref().unwrap().2.is_none());
}

#[tokio::test]
async fn move_emission_returns_each_failure_and_runs_later_handlers() {
    let bad: ExtensionHandler =
        Arc::new(|_, _| Box::pin(async { Err(ExtensionFailure::new("export refused")) }));
    let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = called.clone();
    let good: ExtensionHandler = Arc::new(move |event, _| {
        let seen = seen.clone();
        Box::pin(async move {
            assert!(matches!(event, ExtensionEvent::SessionMoveExport { .. }));
            seen.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(EventResult::None)
        })
    });
    let mut runner = runner(vec![
        extension("bad", EventKind::SessionMoveExport, bad),
        extension("good", EventKind::SessionMoveExport, good),
    ]);
    let failures = runner
        .emit_session_move(ExtensionEvent::SessionMoveExport {
            move_id: "move".into(),
            dir: "/tmp/export".into(),
            signal: AbortSignal::default(),
        })
        .await
        .expect("emit");
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].extension_path, "bad");
    assert!(called.load(std::sync::atomic::Ordering::SeqCst));
}
fn never() -> ExtensionHandler {
    Arc::new(|_, _| Box::pin(std::future::pending()))
}
// senpi#3650: a lifecycle handler that never settles is stopped at the host budget, reported once, and the
// emission moves on to the next handler.
#[tokio::test(start_paused = true)]
async fn lifecycle_handler_past_its_budget_is_reported_and_skipped() {
    use maho_ext_host::handler_budget::*;
    let stalls = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&stalls);
    let ran = Arc::new(Mutex::new(false));
    let after = Arc::clone(&ran);
    let next: ExtensionHandler = Arc::new(move |_, _| {
        *after.lock().unwrap() = true;
        Box::pin(async { Ok(EventResult::None) })
    });
    let mut runner = runner(vec![
        extension("held", EventKind::AgentStart, never()),
        extension("next", EventKind::AgentStart, next),
    ]);
    runner.set_event_handler_budget(
        Arc::new(|| {
            Ok(ExtensionHandlerBudget {
                warn_ms: 0,
                timeout_ms: 100,
            })
        }),
        Arc::new(move |stall: &ExtensionHandlerStall| {
            seen.lock()
                .unwrap()
                .push((stall.event.clone(), stall.stage))
        }),
        None,
    );
    runner.emit(ExtensionEvent::AgentStart).await.unwrap();
    assert_eq!(
        runner
            .errors
            .iter()
            .map(|error| (error.event.as_str(), error.error.as_str()))
            .collect::<Vec<_>>(),
        [("agent_start", "handler timed out after 100ms")]
    );
    assert_eq!(
        *stalls.lock().unwrap(),
        [(
            "agent_start".to_string(),
            ExtensionHandlerStallStage::Timeout
        )]
    );
    assert!(*ran.lock().unwrap());
}
// senpi#3650: with the budget disabled the turn deadline still releases a held turn_start handler.
#[tokio::test(start_paused = true)]
async fn turn_deadline_releases_a_held_lifecycle_handler() {
    use maho_ext_host::handler_budget::*;
    let mut runner = runner(vec![extension("held", EventKind::TurnStart, never())]);
    runner.set_event_handler_budget(
        Arc::new(|| Ok(ExtensionHandlerBudget::UNBOUNDED)),
        Arc::new(|_: &ExtensionHandlerStall| {}),
        Some(Arc::new(|| 3)),
    );
    let releaser = runner.clone();
    let release = async {
        // The emission registers its held wait on its first poll; release turn 3 once it is held.
        let mut released = 0;
        while released == 0 {
            tokio::task::yield_now().await;
            released = releaser.release_held_handlers(3);
        }
        released
    };
    let (emitted, released) = tokio::join!(
        runner.emit(ExtensionEvent::TurnStart {
            turn_index: 0,
            timestamp: 0
        }),
        release
    );
    emitted.unwrap();
    assert_eq!(released, 1);
    assert_eq!(runner.errors.len(), 1);
    assert_eq!(
        runner.errors[0].error,
        "handler released by the turn deadline"
    );
}
// senpi#3650: an invalid budget setting falls back to the defaults, so timely handlers still run in order.
#[tokio::test(start_paused = true)]
async fn invalid_handler_budget_keeps_awaiting_handlers_in_order() {
    use maho_ext_host::handler_budget::*;
    let order = Arc::new(Mutex::new(Vec::new()));
    let first_order = Arc::clone(&order);
    let second_order = Arc::clone(&order);
    let first: ExtensionHandler = Arc::new(move |_, _| {
        let order = Arc::clone(&first_order);
        Box::pin(async move {
            tokio::task::yield_now().await;
            order.lock().unwrap().push("slow");
            Ok(EventResult::None)
        })
    });
    let second: ExtensionHandler = Arc::new(move |_, _| {
        second_order.lock().unwrap().push("next");
        Box::pin(async { Ok(EventResult::None) })
    });
    let mut runner = runner(vec![
        extension("a", EventKind::AgentEnd, first),
        extension("b", EventKind::AgentEnd, second),
    ]);
    runner.set_event_handler_budget(
        Arc::new(|| Err("extensionEventHandlerTimeoutMs must be a non-negative integer".into())),
        Arc::new(|_: &ExtensionHandlerStall| {}),
        None,
    );
    runner
        .emit(ExtensionEvent::AgentEnd {
            messages: Vec::new(),
            aborted: None,
            will_retry: None,
            abort_source: None,
        })
        .await
        .unwrap();
    assert_eq!(*order.lock().unwrap(), ["slow", "next"]);
    assert!(runner.errors.is_empty());
}

// senpi#7069: a hung tool_result handler stops at the deadline and lets later handlers run.
#[tokio::test(start_paused = true)]
async fn tool_result_handler_deadline_and_abort_stop_waiting_and_continue_loop() {
    let ran_after = Arc::new(Mutex::new(false));
    let seen = Arc::clone(&ran_after);
    let hung = extension("hung", EventKind::ToolResult, never());
    let next = extension(
        "next",
        EventKind::ToolResult,
        Arc::new(move |_, _| {
            *seen.lock().unwrap() = true;
            Box::pin(async {
                Ok(EventResult::ToolResult(ToolResultEventResult {
                    is_error: Some(true),
                    ..Default::default()
                }))
            })
        }),
    );
    let mut runner = runner(vec![hung, next]);
    let result = runner
        .emit_tool_result(ToolResultEvent {
            tool_call_id: "call-1".into(),
            tool_name: "bash".into(),
            input: JsonValue::Null,
            content: Vec::new(),
            details: None,
            is_error: false,
            usage: None,
        })
        .await
        .unwrap();
    assert!(*ran_after.lock().unwrap());
    assert_eq!(result.unwrap().is_error, Some(true));
    assert_eq!(runner.errors.len(), 1);
    assert_eq!(runner.errors[0].event, "tool_result");
    assert!(
        runner.errors[0]
            .error
            .contains("the tool result continues without it")
    );
}

// senpi#4438: provider_login_start fires before provider oauth.login and reports handler failures.
#[tokio::test]
async fn provider_login_start_fires_before_oauth_login() {
    use maho_ai::auth::types::{
        AuthEvent, AuthInteraction, AuthPrompt, ModelAuth, OAuthAuth, OAuthCredential,
        ProviderAuthInteraction,
    };
    struct DummyOAuth(Arc<Mutex<Vec<String>>>);
    #[async_trait::async_trait]
    impl OAuthAuth for DummyOAuth {
        fn name(&self) -> &str {
            "dummy"
        }
        async fn login(
            &self,
            _interaction: &ProviderAuthInteraction,
        ) -> anyhow::Result<OAuthCredential> {
            self.0.lock().unwrap().push("login".into());
            Ok(OAuthCredential::new("a", "r", 1000.0))
        }
        async fn refresh(
            &self,
            credential: &OAuthCredential,
            _: &maho_ai::utils::abort::AbortSignal,
        ) -> anyhow::Result<OAuthCredential> {
            Ok(credential.clone())
        }
        async fn to_auth(&self, _: &OAuthCredential) -> anyhow::Result<ModelAuth> {
            Ok(ModelAuth::default())
        }
    }
    struct DummyInteraction;
    #[async_trait::async_trait]
    impl AuthInteraction for DummyInteraction {
        fn signal(&self) -> Option<maho_ai::utils::abort::AbortSignal> {
            None
        }
        async fn prompt(&self, _: AuthPrompt) -> anyhow::Result<String> {
            Ok(String::new())
        }
        fn notify(&self, _: AuthEvent) {}
    }
    let events_seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_hook = Arc::clone(&events_seen);
    let runtime = ExtensionRuntime::default();
    let mut api = ExtensionApi::new(
        LoadedExtension::new("login-ext", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        runtime.clone(),
    );
    api.on(
        EventKind::ProviderLoginStart,
        Arc::new(move |event, _| {
            let seen = Arc::clone(&seen_hook);
            Box::pin(async move {
                if let ExtensionEvent::ProviderLoginStart(start) = event {
                    seen.lock()
                        .unwrap()
                        .push(format!("start:{}", start.provider));
                    start.progress.report("checking");
                }
                Ok(EventResult::None)
            })
        }),
    );
    let runner = ExtensionRunner::new(
        vec![api.registered],
        runtime.clone(),
        EventBus::default(),
        context(),
    );
    let captured_oauth: Arc<Mutex<Option<Arc<dyn OAuthAuth>>>> = Arc::default();
    struct CaptureProvider(Arc<Mutex<Option<Arc<dyn OAuthAuth>>>>);
    impl ExtensionProviderActions for CaptureProvider {
        fn register_provider(
            &self,
            registration: ProviderRegistration,
            _: &str,
        ) -> Result<(), ExtensionFailure> {
            if let ProviderRegistration::Config { config, .. } = registration {
                *self.0.lock().unwrap() = config.oauth;
            }
            Ok(())
        }
        fn unregister_provider(&self, _: &str, _: &str) -> Result<(), ExtensionFailure> {
            Ok(())
        }
    }
    runtime
        .bind_providers(Arc::new(CaptureProvider(Arc::clone(&captured_oauth))))
        .unwrap();
    let config = ProviderConfig {
        oauth: Some(Arc::new(DummyOAuth(Arc::clone(&events_seen)))),
        ..Default::default()
    };
    runtime
        .register_provider(
            ProviderRegistration::Config {
                name: "dummy".into(),
                config: Box::new(config),
            },
            "login-ext",
        )
        .unwrap();
    let oauth = captured_oauth.lock().unwrap().take().unwrap();
    let interaction = ProviderAuthInteraction::new(
        maho_ai::utils::abort::AbortController::new().signal(),
        Arc::new(DummyInteraction),
    );
    oauth.login(&interaction).await.unwrap();
    assert_eq!(*events_seen.lock().unwrap(), ["start:dummy", "login"]);
    drop(runner);
}

#[tokio::test]
async fn before_agent_start_run_last_orders_ordinary_then_third_party_then_builtin() {
    let order = Arc::new(Mutex::new(Vec::<String>::new()));
    let make = |path: &str, run_last: bool| {
        let log = Arc::clone(&order);
        let label = path.to_owned();
        let mut ext = LoadedExtension::new(path, "/tmp".into(), SourceInfo::default());
        ext.handlers.insert(
            EventKind::BeforeAgentStart,
            vec![Arc::new(move |_, _| {
                log.lock().unwrap().push(label.clone());
                Box::pin(async { Ok(EventResult::None) })
            })],
        );
        ext.handler_options.insert(
            EventKind::BeforeAgentStart,
            vec![ExtensionHandlerOptions {
                run_last,
                ..Default::default()
            }],
        );
        ext
    };
    let mut runner = runner(vec![
        make("<builtin:mcp>", true),
        make("third-party-last", true),
        make("ordinary", false),
    ]);
    runner.emit_before_agent_start(before()).await.unwrap();
    assert_eq!(
        *order.lock().unwrap(),
        ["ordinary", "third-party-last", "<builtin:mcp>"]
    );
}

#[tokio::test]
async fn mcp_servers_change_and_extension_connects_flag() {
    let seen = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let seen_cb = Arc::clone(&seen);
    let runtime = ExtensionRuntime::default();
    let mut api = ExtensionApi::new(
        LoadedExtension::new("ext", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        runtime.clone(),
    );
    let notify = Arc::new(tokio::sync::Notify::new());
    let notify_cb = Arc::clone(&notify);
    api.on(
        EventKind::McpServersChange,
        Arc::new(move |event, _| {
            if let ExtensionEvent::McpServersChange(change) = event {
                seen_cb
                    .lock()
                    .unwrap()
                    .push(change.servers.iter().map(|s| s.name.clone()).collect());
                notify_cb.notify_one();
            }
            Box::pin(async { Ok(EventResult::None) })
        }),
    );
    let mut runner = ExtensionRunner::new(
        vec![api.registered.clone()],
        runtime,
        EventBus::default(),
        context(),
    );
    assert!(runner.extension_connects_mcp_servers());
    struct NoopActions;
    impl ExtensionActions for NoopActions {
        fn send_message(
            &self,
            _: CustomMessage,
            _: SendMessageOptions,
        ) -> Result<(), ExtensionFailure> {
            Ok(())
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
            Ok(Vec::new())
        }
    }
    runner.bind_core(Arc::new(NoopActions), context());
    api.register_mcp_server(
        "dyn",
        McpServerDeclaration {
            command: Some("node".into()),
            ..Default::default()
        },
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), notify.notified())
        .await
        .expect("mcp_servers_change emitted");
    assert_eq!(*seen.lock().unwrap(), vec![vec!["dyn".to_string()]]);

    let notified = notify.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    std::thread::spawn(move || {
        api.register_mcp_server(
            "outside-runtime",
            McpServerDeclaration {
                command: Some("node".into()),
                ..Default::default()
            },
        );
    })
    .join()
    .expect("registration thread completes");
    tokio::time::timeout(std::time::Duration::from_secs(2), notified)
        .await
        .expect("registration outside a Tokio runtime emits the change");
    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            vec!["dyn".to_string()],
            vec!["dyn".to_string(), "outside-runtime".to_string()]
        ]
    );
}
