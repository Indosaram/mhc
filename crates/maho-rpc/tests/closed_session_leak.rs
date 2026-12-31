#![cfg(unix)]
use maho_ai::types::{
    AssistantMessage, AssistantMessageEvent, AssistantMessageEventStream, ContentBlock, DoneReason,
    ErrorReason, StopReason, TextContent, ToolCall, Usage,
};
use maho_core::{
    agent_session::{AgentSession, AgentSessionConfig, ExtensionBindings, PromptOptions},
    auth_storage::AuthStorage,
    model_runtime::{CreateModelRuntimeOptions, ModelRuntime},
    session_manager::SessionManager,
    settings_manager::{InMemorySettingsStorage, SettingsManager},
};
use maho_ext_api::{
    EventBus, EventKind, EventResult, ExtensionContext, ExtensionRuntime, LoadedExtension,
    RegisteredTool, SourceInfo, ToolDefinition, ToolResult,
};
use maho_ext_host::runner::ExtensionRunner;
use maho_rpc::connection_handler::RpcConnectionHandler;
use serde_json::Value;
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

struct NoopUi;
impl maho_ext_api::ExtensionUi for NoopUi {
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
    fn notify(&self, _: &str, _: maho_ext_api::NotificationType) {}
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
    ) -> maho_ext_api::ExtensionFuture<'_, Value> {
        Box::pin(async { Ok(Value::Null) })
    }
    fn theme(&self) -> maho_ext_api::Theme {
        Default::default()
    }
}

fn count_lock_fds_in_dir(dir: &std::path::Path) -> usize {
    #[cfg(target_os = "linux")]
    {
        let Ok(entries) = std::fs::read_dir("/proc/self/fd") else {
            return 0;
        };
        entries
            .flatten()
            .filter_map(|entry| std::fs::read_link(entry.path()).ok())
            .filter(|target| {
                target.starts_with(dir)
                    && target
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.ends_with(".jsonl.lock"))
            })
            .count()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = dir;
        0
    }
}

fn make_session(
    dir: &std::path::Path,
    stream_fn: maho_agent::StreamFn,
    custom_tools: Vec<ToolDefinition>,
) -> AgentSession {
    let cwd = dir.to_string_lossy().into_owned();
    let sessions_dir = dir.join("sessions");
    let faux =
        maho_ai::providers::faux::faux_provider(Default::default()).expect("valid faux provider");
    let model = faux.get_model(Some("faux-1")).expect("model");
    let credentials = AuthStorage::in_memory(Default::default());
    credentials
        .set(
            &model.provider,
            Some(serde_json::json!({"type": "api_key", "key": "faux-test"})),
        )
        .expect("store faux credential");
    let runtime = ModelRuntime::create_sync(CreateModelRuntimeOptions {
        models_path: Some(dir.join("models.json")),
        auth_path: Some(dir.join("auth.json")),
        credentials: Some(Arc::new(credentials)),
        providers: Some(vec![faux.provider.clone()]),
        ..Default::default()
    })
    .expect("valid model runtime");
    let session_manager = SessionManager::create(&cwd, Some(&sessions_dir.to_string_lossy()), None);
    let active_names = if custom_tools.is_empty() {
        None
    } else {
        Some(custom_tools.iter().map(|t| t.name.clone()).collect())
    };
    AgentSession::new(AgentSessionConfig {
        agent: {
            let agent = maho_agent::Agent::new(maho_agent::AgentOptions {
                stream_fn: Some(stream_fn),
                ..Default::default()
            });
            agent.set_model(model);
            agent
        },
        session_manager,
        settings_manager: SettingsManager::from_storage(
            Box::new(InMemorySettingsStorage::default()),
            false,
        ),
        cwd: cwd.clone(),
        agent_dir: Some(cwd),
        fallback_now: None,
        retry_random: None,
        scoped_models: vec![],
        favorite_models: vec![],
        flag_values: Default::default(),
        custom_tools,
        model_runtime: Some(runtime),
        model_registry: None,
        uses_default_stream_function: Some(false),
        initial_active_tool_names: active_names,
        default_tool_names: None,
        eval_only_tool_names: None,
        allowed_tool_names: None,
        excluded_tool_names: None,
        base_tools_override: None,
        session_start_event: None,
        auto_title_sessions: Some(false),
    })
    .expect("agent session")
}

fn noop_stream() -> maho_agent::StreamFn {
    Arc::new(|_, _, _| AssistantMessageEventStream::assistant())
}

fn make_caching_runner_with_tools(
    session: &AgentSession,
    path: &str,
    tools: Vec<ToolDefinition>,
) -> (ExtensionRunner, Arc<Mutex<Option<ExtensionContext>>>) {
    let mut ext = LoadedExtension::new(path, path.into(), SourceInfo::default());
    for definition in tools {
        ext.tools.push(RegisteredTool {
            definition,
            source_info: SourceInfo::default(),
        });
    }
    let cached_ctx: Arc<Mutex<Option<ExtensionContext>>> = Arc::default();
    let slot = Arc::clone(&cached_ctx);
    ext.handlers
        .entry(EventKind::SessionStart)
        .or_default()
        .push(Arc::new(move |_event, ctx| {
            *slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ctx.clone());
            Box::pin(async { Ok(EventResult::None) })
        }));
    let ctx = session.extension_context(Arc::new(NoopUi));
    (
        ExtensionRunner::new(
            vec![ext],
            ExtensionRuntime::default(),
            EventBus::default(),
            ctx,
        ),
        cached_ctx,
    )
}

fn make_caching_runner(
    session: &AgentSession,
    path: &str,
) -> (ExtensionRunner, Arc<Mutex<Option<ExtensionContext>>>) {
    make_caching_runner_with_tools(session, path, vec![])
}

async fn attach_handler(session: &AgentSession) -> RpcConnectionHandler {
    let handler = RpcConnectionHandler::create_with_shutdown_handler(
        session.clone(),
        Arc::new(|_| {}),
        Vec::new(),
        None,
        None,
    )
    .await;
    session.bind_extensions(ExtensionBindings::default()).await;
    handler
}

#[tokio::test]
async fn rpc_close_drops_session_runner_runtime_and_lock_fd() {
    let temp = tempfile::tempdir().expect("tempdir");
    let baseline_locks = count_lock_fds_in_dir(temp.path());

    let (session_weak, runner_weak, runtime_alive) = {
        let session = make_session(temp.path(), noop_stream(), vec![]);
        let (runner, _) = make_caching_runner(&session, "ext-cache-close");
        let runner_weak = Arc::downgrade(&runner.extensions);
        let runtime_alive = runner.runtime.weak_state_alive();
        session.set_extension_runner(runner).await;
        let handler = attach_handler(&session).await;
        let session_weak = session.weak_accessor();
        handler.dispose().await;
        drop(handler);
        drop(session);
        (session_weak, runner_weak, runtime_alive)
    };

    assert!(session_weak().is_none(), "AgentSession leaked after close");
    assert!(
        runner_weak.upgrade().is_none(),
        "ExtensionRunner leaked after close"
    );
    assert!(!runtime_alive(), "ExtensionRuntime leaked after close");
    assert_eq!(count_lock_fds_in_dir(temp.path()), baseline_locks);
}

#[tokio::test]
async fn new_session_drops_previous_runner_and_runtime() {
    let temp = tempfile::tempdir().expect("tempdir");
    let session = make_session(temp.path(), noop_stream(), vec![]);
    let (mut runner, _) = make_caching_runner(&session, "ext-cache-new-session");
    runner.set_runtime_factory(Arc::new(|context| {
        Box::pin(async move {
            let ext = LoadedExtension::new(
                "ext-cache-new-session",
                "ext-cache-new-session".into(),
                SourceInfo::default(),
            );
            Ok(ExtensionRunner::new(
                vec![ext],
                ExtensionRuntime::default(),
                EventBus::default(),
                context,
            ))
        })
    }));
    let old_runner_weak = Arc::downgrade(&runner.extensions);
    let old_runtime_alive = runner.runtime.weak_state_alive();
    session.set_extension_runner(runner).await;
    session.bind_extensions(ExtensionBindings::default()).await;

    assert!(session.new_session(None).await.expect("new_session"));

    assert!(
        old_runner_weak.upgrade().is_none(),
        "previous ExtensionRunner leaked after new_session"
    );
    assert!(
        !old_runtime_alive(),
        "previous ExtensionRuntime leaked after new_session"
    );
    session.dispose().await;
}

#[tokio::test]
async fn extension_callbacks_after_close_return_stale_error_without_panic() {
    let temp = tempfile::tempdir().expect("tempdir");
    let session = make_session(temp.path(), noop_stream(), vec![]);
    let (runner, cached_ctx) = make_caching_runner(&session, "ext-late-callback");
    let runtime = runner.runtime.clone();
    session.set_extension_runner(runner).await;
    let handler = attach_handler(&session).await;
    let captured = cached_ctx
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        .expect("captured ctx");

    handler.dispose().await;
    drop(handler);
    drop(session);

    let err_runtime = runtime.assert_active().expect_err("stale runtime");
    assert!(err_runtime.message.contains("stale"));
    assert_eq!(
        runtime.session_actions().err().expect("stale").message,
        err_runtime.message
    );
    let actions = captured
        .session_manager
        .extension_context_actions()
        .expect("context actions adapter");
    assert_eq!(
        actions
            .prepare_provider_request(Vec::new())
            .await
            .err()
            .expect("stale prepare_provider_request")
            .message,
        err_runtime.message
    );
}

fn assistant_message(
    content: Vec<ContentBlock>,
    stop_reason: StopReason,
    error_message: Option<String>,
) -> AssistantMessage {
    AssistantMessage {
        content,
        prompt_cache_breakpoint: None,
        prompt_cache_diagnostics: None,
        api: "openai-responses".into(),
        provider: "openai".into(),
        model: "gpt-4o".into(),
        response_model: None,
        response_id: None,
        thinking_level: None,
        provider_thinking_level: None,
        diagnostics: None,
        usage: Usage::default(),
        stop_reason,
        stop_details: None,
        deferred: None,
        error_message,
        error_cause: None,
        provider_diagnostic: None,
        abort_source: None,
        failure_source: None,
        credential_served_recently: None,
        raw_stop_reason: None,
        end_turn: None,
        timing: None,
        timestamp: 0,
    }
}

#[tokio::test]
async fn close_during_running_turn_tool_and_compaction_releases_session() {
    let temp = tempfile::tempdir().expect("tempdir");
    let baseline_locks = count_lock_fds_in_dir(temp.path());

    // 1. Running turn + background task + compaction attempt
    let stream_started = Arc::new(Notify::new());
    let started_tx = Arc::clone(&stream_started);
    let (session_weak, runner_weak, runtime_alive, turn_task, bg_job, after_close) = {
        let session = make_session(
            temp.path(),
            Arc::new(move |_model, _ctx, opts| {
                let stream = AssistantMessageEventStream::assistant();
                let stream_clone = stream.clone();
                let signal = opts
                    .as_ref()
                    .and_then(|o| o.simple.stream.request.signal.clone());
                started_tx.notify_one();
                tokio::spawn(async move {
                    if let Some(signal) = signal {
                        signal.cancelled().await;
                    }
                    stream_clone.push(AssistantMessageEvent::Error {
                        reason: ErrorReason::Aborted,
                        error: assistant_message(
                            vec![ContentBlock::Text(TextContent {
                                text: String::new(),
                                text_signature: None,
                                audience: None,
                            })],
                            StopReason::Aborted,
                            Some("aborted".into()),
                        ),
                    });
                    stream_clone.end(None);
                });
                stream
            }),
            vec![],
        );
        let (runner, _) = make_caching_runner(&session, "ext-running-turn");
        let runner_weak = Arc::downgrade(&runner.extensions);
        let runtime_alive = runner.runtime.weak_state_alive();
        session.set_extension_runner(runner).await;
        let handler = attach_handler(&session).await;
        let session_weak = session.weak_accessor();
        let prompt_session = session.clone();
        let turn_task = tokio::spawn(async move {
            let _ = prompt_session
                .prompt("hold turn", PromptOptions::default())
                .await;
        });
        let compact_session = session.clone();
        let compact_task = tokio::spawn(async move {
            let _ = compact_session.compact(None).await;
        });
        let after_close = Arc::new(Notify::new());
        let after_close_rx = Arc::clone(&after_close);
        let weak_bg = session.weak_accessor();
        let bg_job = tokio::spawn(async move {
            after_close_rx.notified().await;
            weak_bg().is_none()
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), stream_started.notified())
            .await
            .expect("turn started");

        handler.dispose().await;
        drop(handler);
        drop(session);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), compact_task)
            .await
            .expect("compact task finished");
        (
            session_weak,
            runner_weak,
            runtime_alive,
            turn_task,
            bg_job,
            after_close,
        )
    };
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), turn_task)
        .await
        .expect("turn task finished");
    // Drain any already-ready detached idle-settlement tasks spawned as the turn ended before
    // waking `bg_job` via the LIFO slot.
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    after_close.notify_one();
    let bg_saw_dropped = tokio::time::timeout(std::time::Duration::from_secs(5), bg_job)
        .await
        .expect("bg job finished")
        .expect("bg job joined");
    assert!(bg_saw_dropped, "background weak accessor saw live session");
    assert!(session_weak().is_none());
    assert!(runner_weak.upgrade().is_none());
    assert!(!runtime_alive());

    // 2. Running tool aborted on close
    let tool_started = Arc::new(Notify::new());
    let tool_started_tx = Arc::clone(&tool_started);
    let tool = ToolDefinition::new(
        "blocking_test_tool",
        "blocks until aborted",
        serde_json::json!({"type": "object", "properties": {}}),
        Arc::new(move |call| {
            let started = Arc::clone(&tool_started_tx);
            Box::pin(async move {
                started.notify_one();
                call.signal.cancelled().await;
                Ok(ToolResult::text("aborted"))
            })
        }),
    );
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (session_weak, runner_weak, runtime_alive, turn_task) = {
        let calls_clone = Arc::clone(&calls);
        let session = make_session(
            temp.path(),
            Arc::new(move |_, _, _| {
                let stream = AssistantMessageEventStream::assistant();
                let n = calls_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let (done_reason, msg) = if n == 0 {
                    (
                        DoneReason::ToolUse,
                        assistant_message(
                            vec![ContentBlock::ToolCall(ToolCall {
                                id: "call_1".into(),
                                name: "blocking_test_tool".into(),
                                arguments: serde_json::Map::new(),
                                thought_signature: None,
                                error_message: None,
                                incomplete: None,
                                namespace: None,
                            })],
                            StopReason::ToolUse,
                            None,
                        ),
                    )
                } else {
                    (
                        DoneReason::Stop,
                        assistant_message(
                            vec![ContentBlock::Text(TextContent {
                                text: "done".into(),
                                text_signature: None,
                                audience: None,
                            })],
                            StopReason::Stop,
                            None,
                        ),
                    )
                };
                stream.push(AssistantMessageEvent::Done {
                    reason: done_reason,
                    message: msg.clone(),
                });
                stream.end(Some(msg));
                stream
            }),
            vec![],
        );
        let (runner, _) = make_caching_runner_with_tools(&session, "ext-running-tool", vec![tool]);
        let runner_weak = Arc::downgrade(&runner.extensions);
        let runtime_alive = runner.runtime.weak_state_alive();
        session.set_extension_runner(runner).await;
        let handler = attach_handler(&session).await;
        let session_weak = session.weak_accessor();
        let prompt_session = session.clone();
        let turn_task = tokio::spawn(async move {
            let _ = prompt_session
                .prompt("run tool", PromptOptions::default())
                .await;
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), tool_started.notified())
            .await
            .expect("tool started");

        handler.dispose().await;
        drop(handler);
        drop(session);
        (session_weak, runner_weak, runtime_alive, turn_task)
    };
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), turn_task)
        .await
        .expect("tool turn finished");
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert!(session_weak().is_none());
    assert!(runner_weak.upgrade().is_none());
    assert!(!runtime_alive());
    assert_eq!(count_lock_fds_in_dir(temp.path()), baseline_locks);
}

#[tokio::test]
async fn resume_and_shared_cwd_sessions_close_cleanly() {
    let temp = tempfile::tempdir().expect("tempdir");
    let baseline_locks = count_lock_fds_in_dir(temp.path());

    // Two sessions sharing the same cwd close independently.
    let session_a = make_session(temp.path(), noop_stream(), vec![]);
    let session_file = session_a.session_file().expect("persistent session file");
    let (runner_a, _) = make_caching_runner(&session_a, "ext-shared-a");
    let runner_a_weak = Arc::downgrade(&runner_a.extensions);
    let runtime_a_alive = runner_a.runtime.weak_state_alive();
    session_a.set_extension_runner(runner_a).await;
    let handler_a = attach_handler(&session_a).await;

    let session_b = make_session(temp.path(), noop_stream(), vec![]);
    let (mut runner_b, _) = make_caching_runner(&session_b, "ext-shared-b");
    runner_b.set_runtime_factory(Arc::new(|context| {
        Box::pin(async move {
            let ext =
                LoadedExtension::new("ext-shared-b", "ext-shared-b".into(), SourceInfo::default());
            Ok(ExtensionRunner::new(
                vec![ext],
                ExtensionRuntime::default(),
                EventBus::default(),
                context,
            ))
        })
    }));
    let runner_b_weak = Arc::downgrade(&runner_b.extensions);
    let runtime_b_alive = runner_b.runtime.weak_state_alive();
    session_b.set_extension_runner(runner_b).await;
    let handler_b = attach_handler(&session_b).await;

    let session_a_weak = session_a.weak_accessor();
    handler_a.dispose().await;
    drop(handler_a);
    drop(session_a);
    assert!(session_a_weak().is_none());
    assert!(runner_a_weak.upgrade().is_none());
    assert!(!runtime_a_alive());
    assert!(runner_b_weak.upgrade().is_some());
    assert!(runtime_b_alive());

    // Resume session A's file in session B, then close session B.
    assert!(
        session_b
            .switch_session(&session_file)
            .await
            .expect("resume closed session")
    );
    let session_b_weak = session_b.weak_accessor();
    handler_b.dispose().await;
    drop(handler_b);
    drop(session_b);
    assert!(session_b_weak().is_none());
    assert!(runner_b_weak.upgrade().is_none());
    assert!(!runtime_b_alive());
    assert_eq!(count_lock_fds_in_dir(temp.path()), baseline_locks);
}
