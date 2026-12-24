use maho_codemode::{
    environments::js_environments::{JsEnvironments, JsEnvironmentsOptions},
    extension::session_manager_proxy::{
        SessionDisposeFuture, SessionManagerLifecycle, SessionManagerProxy,
    },
    kernels::js::context_manager::JavaScriptKernel,
    tool::{
        detached_cell_manager::EvalDetachedCellManager, eval_tool::create_eval_tool,
        eval_tool_options::*, image_resize::*, types::*,
    },
};
use maho_tools::definition::{AbortSignal, ToolCall};
use serde_json::json;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

struct Manager(Arc<JavaScriptKernel>);
impl EvalKernelManager for Manager {
    fn get_kernel(&self, _: EvalLanguage) -> EvalKernelFuture<'_, Arc<dyn EvalKernel>> {
        Box::pin(async { Ok(self.0.clone() as Arc<dyn EvalKernel>) })
    }
}
impl SessionManagerLifecycle for Manager {
    fn dispose(&self) -> SessionDisposeFuture<'_> {
        Box::pin(async { self.0.close().await.map_err(|error| error.to_string()) })
    }
}
struct Images;
impl EvalImageSdk for Images {
    fn resize_image<'a>(
        &'a self,
        _: Vec<u8>,
        _: &'a str,
        _: Option<usize>,
    ) -> ImageFuture<'a, Option<ResizedImage>> {
        Box::pin(async { panic!("text-only scenario") })
    }
    fn convert_to_png<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
    ) -> ImageFuture<'a, Option<EvalImageContent>> {
        Box::pin(async { panic!("text-only scenario") })
    }
}
struct Executor(tokio::sync::mpsc::UnboundedSender<()>);
impl maho_codemode::bridges::output_bridge::OutputExecuteTool for Executor {
    fn execute_tool<'a>(
        &'a self,
        _: &'a str,
        _: serde_json::Value,
        options: maho_ext_api::ExecuteToolOptions,
    ) -> maho_ext_api::ExecuteToolFuture<'a> {
        Box::pin(async move {
            self.0.send(()).expect("host call receiver");
            options
                .signal
                .expect("host call cancellation signal")
                .cancelled()
                .await;
            Err(maho_ext_api::ExecuteToolError {
                code: maho_ext_api::ExecuteToolErrorCode::Blocked,
                tool_name: "park".into(),
                message: "cancelled host call".into(),
                active_tools: vec![],
            })
        })
    }
}

struct CapacityKernel {
    admitted: tokio::sync::mpsc::UnboundedSender<String>,
    pending: Mutex<HashMap<String, tokio::sync::oneshot::Sender<serde_json::Value>>>,
}

struct PanickingExecutor {
    entered: tokio::sync::mpsc::UnboundedSender<()>,
    release: Arc<tokio::sync::Notify>,
}
impl maho_codemode::bridges::output_bridge::OutputExecuteTool for PanickingExecutor {
    fn execute_tool<'a>(
        &'a self,
        _: &'a str,
        _: serde_json::Value,
        _: maho_ext_api::ExecuteToolOptions,
    ) -> maho_ext_api::ExecuteToolFuture<'a> {
        Box::pin(async move {
            self.entered.send(()).expect("host entered");
            self.release.notified().await;
            panic!("host tool panic fixture");
        })
    }
}

#[tokio::test]
async fn host_tool_panic_settles_cell_and_releases_kernel_queue() {
    for detached in [false, true] {
        let kernel = Arc::new(
            JavaScriptKernel::start(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR")),
                "panic-lifecycle",
                4,
                None,
            )
            .await
            .expect("kernel"),
        );
        let cells = Arc::new(Mutex::new(EvalDetachedCellManager::new(Default::default())));
        let (entered, mut host_calls) = tokio::sync::mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Notify::new());
        let (settled, mut settlements) = tokio::sync::mpsc::unbounded_channel();
        let mut options = CreateEvalToolOptions::new(
            Arc::new(Manager(kernel.clone())),
            Arc::new(PanickingExecutor {
                entered,
                release: release.clone(),
            }),
            cells.clone(),
            Arc::new(Images),
        );
        options.mode = "tui".into();
        options.on_cell_settled = Some(Arc::new(move |event| {
            settled.send(event).expect("settled receiver");
        }));
        let options = Arc::new(options);
        let tool = create_eval_tool(options.clone()).expect("eval tool");
        let steering = maho_ext_api::AbortSignal::default();
        let steering_signal = steering.clone();
        let run = tokio::spawn(async move {
            maho_codemode::tool::run_eval_cell::run_eval_cell(
                options,
                EvalCellInvocation {
                    cell_id: "panicking-cell".into(),
                    input: EvalToolInput {
                        language: EvalLanguage::Js,
                        code: "await tool.crash({})".into(),
                        summary: "panic recovery".into(),
                        action: None,
                        timeout: None,
                        on_timeout: Some(TimeoutBehavior::Detach),
                        reset: None,
                        isolate: None,
                        language_inferred: None,
                    },
                    signal: maho_ai::utils::abort::AbortController::new().signal(),
                    steering_signal: Some(steering_signal),
                    on_update: None,
                    context: None,
                    model: None,
                    mode: "tui".into(),
                    owner_session_id: None,
                },
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(10), host_calls.recv())
            .await
            .expect("host started")
            .expect("host event");
        if detached {
            steering.abort();
        }
        let mut run = Some(run);
        if detached {
            let result = tokio::time::timeout(Duration::from_secs(5), run.take().expect("run"))
                .await
                .expect("detached")
                .expect("join")
                .expect("result");
            assert_eq!(result.details["cells"][0]["status"], "detached");
        }

        release.notify_one();

        tokio::time::timeout(Duration::from_secs(10), settlements.recv())
            .await
            .expect("settled")
            .expect("settlement event");
        if let Some(run) = run {
            let error = run
                .await
                .expect("join")
                .expect_err("panic returned as error");
            assert!(error.to_string().contains("host tool panic fixture"));
        }
        assert_eq!(
            cells
                .lock()
                .expect("cells")
                .peek("panicking-cell")
                .expect("snapshot")
                .state,
            maho_codemode::tool::detached_cell_contract::EvalDetachedCellState::Failed
        );
        assert!(
            cells
                .lock()
                .expect("cells")
                .live_cells(None, None)
                .is_empty()
        );
        let next = tokio::time::timeout(
            Duration::from_secs(10),
            (tool.execute)(ToolCall {
                id: "after-panic",
                params: json!({"language":"js","code":"print(42)","summary":"queue recovered"}),
                signal: AbortSignal::default(),
                on_update: None,
                context: None,
            }),
        )
        .await;
        kernel.close().await.expect("close kernel");
        assert_ne!(
            next.expect("next cell finishes")
                .expect("next result")
                .is_error,
            Some(true)
        );
    }
}
#[tokio::test]
async fn load_magic_runs_the_file_read_when_its_turn_comes() {
    let root = tempfile::tempdir().expect("root");
    let kernel = Arc::new(
        JavaScriptKernel::start(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")),
            "load-magic",
            4,
            None,
        )
        .await
        .expect("kernel"),
    );
    let cells = Arc::new(Mutex::new(EvalDetachedCellManager::new(Default::default())));
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
    let options = Arc::new(CreateEvalToolOptions::new(
        Arc::new(Manager(kernel.clone())),
        Arc::new(Executor(sender)),
        cells,
        Arc::new(Images),
    ));
    let run = |code: &str| {
        maho_codemode::tool::run_eval_cell::run_eval_cell(
            options.clone(),
            EvalCellInvocation {
                cell_id: format!("load-{}", code.len()),
                input: EvalToolInput {
                    language: EvalLanguage::Js,
                    code: code.into(),
                    summary: "load".into(),
                    action: None,
                    timeout: None,
                    on_timeout: Some(TimeoutBehavior::Error),
                    reset: None,
                    isolate: None,
                    language_inferred: None,
                },
                signal: maho_ai::utils::abort::AbortController::new().signal(),
                steering_signal: None,
                on_update: None,
                context: Some(EvalInvocationContext {
                    model: None,
                    cwd: root.path().into(),
                    thinking_level: None,
                    goal_store_file: None,
                }),
                model: None,
                mode: "print".into(),
                owner_session_id: None,
            },
        )
    };
    std::fs::write(
        root.path().join("cell.js"),
        "globalThis.loaded = 6 * 7; print(loaded)",
    )
    .expect("cell file");
    let loaded = tokio::time::timeout(Duration::from_secs(10), run("%load cell.js"))
        .await
        .expect("bounded")
        .expect("loaded");
    let missing = tokio::time::timeout(Duration::from_secs(10), run("%load nope.js"))
        .await
        .expect("bounded");
    kernel.close().await.expect("close kernel");
    assert!(
        serde_json::to_string(&loaded.content)
            .expect("content")
            .contains("42"),
        "{:?}",
        loaded.content
    );
    let missing = match missing {
        Ok(result) => serde_json::to_string(&result.content).expect("content"),
        Err(error) => error.to_string(),
    };
    assert!(missing.contains("file not found: nope.js"), "{missing}");
}
impl EvalKernel for CapacityKernel {
    fn run(&self, input: EvalKernelRunInput) -> EvalKernelFuture<'_, serde_json::Value> {
        Box::pin(async move {
            let (sender, receiver) = tokio::sync::oneshot::channel();
            self.pending
                .lock()
                .map_err(|error| error.to_string())?
                .insert(input.cell_id.clone(), sender);
            if let Some(started) = input.on_started {
                started();
            }
            self.admitted
                .send(input.cell_id)
                .map_err(|error| error.to_string())?;
            receiver.await.map_err(|error| error.to_string())
        })
    }
    fn cancel_queued<'a>(&'a self, _: &'a str, _: &'a str) -> EvalKernelFuture<'a, bool> {
        Box::pin(async { Ok(false) })
    }
    fn interrupt<'a>(
        &'a self,
        _: &'a str,
        id: Option<&'a str>,
    ) -> EvalKernelFuture<'a, KernelInterruptHandle> {
        Box::pin(async move {
            if let Some(id) = id
                && let Some(sender) = self
                    .pending
                    .lock()
                    .map_err(|error| error.to_string())?
                    .remove(id)
            {
                let _=sender.send(json!({"type":"result","cellId":id,"ok":false,"error":{"message":"interrupted"},"durationMs":0}));
            }
            Ok(KernelInterruptHandle {
                state_retained: Box::pin(async { Ok(true) }),
                note: None,
            })
        })
    }
    fn queue_snapshot(&self) -> (Option<String>, Vec<String>) {
        (None, vec![])
    }
    fn deliver_tool_reply(&self, _: serde_json::Value) -> Result<(), String> {
        panic!("capacity fixture has no host calls")
    }
    fn reset(&self) -> EvalKernelFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn close(&self) -> EvalKernelFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}
struct CapacityManager(Arc<CapacityKernel>);
impl EvalKernelManager for CapacityManager {
    fn get_kernel(&self, _: EvalLanguage) -> EvalKernelFuture<'_, Arc<dyn EvalKernel>> {
        Box::pin(async { Ok(self.0.clone() as Arc<dyn EvalKernel>) })
    }
}

#[tokio::test(start_paused = true)]
async fn resolved_file_and_environment_capacity_is_enforced_by_callable() {
    use maho_codemode::{
        config::settings::*, tool::detached_cell_manager::DetachedCellManagerOptions,
    };
    for (file, environment, capacity) in [
        (json!({}), None, 15),
        (json!({"maxDetachedCells":4}), None, 4),
        (json!({"maxDetachedCells":4}), Some("2"), 2),
        (json!({"maxDetachedCells":4}), Some("0"), 4),
        (json!({"maxDetachedCells":4}), Some("bad"), 4),
    ] {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join(".omo")).unwrap();
        std::fs::write(root.path().join(".omo/codemode.json"), file.to_string()).unwrap();
        let mut loaded = load_codemode_settings(root.path(), root.path())
            .await
            .unwrap();
        assert!(loaded.warnings.is_empty());
        let environment = environment
            .map(|value| {
                Environment::from([("SENPI_CODEMODE_MAX_DETACHED_CELLS".into(), value.into())])
            })
            .unwrap_or_default();
        loaded.settings.max_detached_cells =
            resolve_max_detached_cells(&loaded.settings, &environment);
        loaded.settings.foreground_window_seconds = 1.0;
        let cells = Arc::new(Mutex::new(EvalDetachedCellManager::new(
            DetachedCellManagerOptions {
                max_detached_cells: loaded.settings.max_detached_cells.ceil() as usize,
                ..Default::default()
            },
        )));
        let (sender, mut admitted) = tokio::sync::mpsc::unbounded_channel();
        let kernel = Arc::new(CapacityKernel {
            admitted: sender,
            pending: Mutex::new(HashMap::new()),
        });
        let (host, _unused) = tokio::sync::mpsc::unbounded_channel();
        let tool = create_eval_tool(Arc::new(CreateEvalToolOptions {
            completion_handles: std::sync::Arc::new(Default::default()),
            eval_handle_host: None,
            owner_session_id: None,
            kernel_manager: Arc::new(CapacityManager(kernel)),
            executor: Arc::new(Executor(host)),
            list_tools: None,
            complete: None,
            settings: loaded.settings,
            artifacts_dir: None,
            image_sdk: Arc::new(Images),
            cell_manager: cells.clone(),
            on_cell_settled: None,
            prompt: Default::default(),
            runtimes: HashMap::new(),
            mode: "tui".into(),
            active_kernel_preludes: None,
            renderer_lookup: None,
        }))
        .unwrap();
        for index in 0..=capacity {
            let execute = tool.execute.clone();
            let call = tokio::spawn(async move {
                execute(ToolCall {
                    id: &format!("capacity-{index}"),
                    params: json!({"language":"js","code":"fixture","summary":"capacity"}),
                    signal: AbortSignal::default(),
                    on_update: None,
                    context: None,
                })
                .await
            });
            assert_eq!(admitted.recv().await.unwrap(), format!("capacity-{index}"));
            tokio::time::advance(Duration::from_secs(1)).await;
            let result = call.await.unwrap().unwrap();
            let details = result.details.as_ref().unwrap();
            if index < capacity {
                assert_eq!(details["cells"][0]["status"], "detached");
            } else {
                assert_eq!(details["isError"], true);
                assert_eq!(details["code"], "eval_background_capacity_reached");
                assert_eq!(details["cells"][0]["status"], "cancelled");
            }
        }
        let refused = cells
            .lock()
            .unwrap()
            .peek(&format!("capacity-{capacity}"))
            .unwrap();
        assert_eq!(
            refused.state,
            maho_codemode::tool::detached_cell_contract::EvalDetachedCellState::Cancelled
        );
        assert_eq!(cells.lock().unwrap().list().0.len(), capacity);
        EvalDetachedCellManager::dispose(&cells).await.unwrap();
        assert!(cells.lock().unwrap().list().0.is_empty());
    }
}

#[tokio::test]
async fn callable_eval_is_cancelled_by_session_replacement_before_worker_retirement() {
    let kernel = Arc::new(
        JavaScriptKernel::start(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")),
            "callable-lifecycle",
            4,
            None,
        )
        .await
        .unwrap(),
    );
    let proxy = Arc::new(SessionManagerProxy::default());
    assert!(
        proxy
            .replace(proxy.begin_replacement(), Arc::new(Manager(kernel.clone())))
            .await
    );
    let (started, mut events) = tokio::sync::mpsc::unbounded_channel();
    let options = Arc::new(CreateEvalToolOptions {
        completion_handles: std::sync::Arc::new(Default::default()),
        eval_handle_host: None,
        owner_session_id: None,
        kernel_manager: proxy.clone(),
        executor: Arc::new(Executor(started)),
        list_tools: None,
        complete: None,
        settings: Default::default(),
        artifacts_dir: None,
        image_sdk: Arc::new(Images),
        cell_manager: Arc::new(Mutex::new(EvalDetachedCellManager::new(Default::default()))),
        on_cell_settled: None,
        prompt: Default::default(),
        runtimes: HashMap::new(),
        mode: "print".into(),
        active_kernel_preludes: None,
        renderer_lookup: None,
    });
    let tool = create_eval_tool(options).unwrap();
    let execute = tool.execute.clone();
    let mut run = tokio::spawn(async move {
        execute(ToolCall { id:"lifecycle-cell", params:json!({"language":"js","code":"await tool.park({}); 42", "summary":"lifecycle proof", "on_timeout":"error"}), signal:AbortSignal::default(), on_update:None, context:None }).await
    });
    let startup = tokio::time::timeout(Duration::from_secs(10), events.recv()).await;
    let result = if matches!(&startup, Ok(Some(()))) {
        proxy.begin_replacement();
        Some(tokio::time::timeout(Duration::from_secs(2), &mut run).await)
    } else {
        None
    };
    if !matches!(&result, Some(Ok(_))) {
        run.abort();
        let _ = run.await;
    }
    proxy.dispose().await;
    let closed = kernel.close().await;
    startup
        .expect("host callback must arrive before replacement")
        .expect("host callback channel closed");
    closed.unwrap();
    assert!(kernel.pid().is_none());
    eprintln!("cleanup: callable-lifecycle worker closed; pid None");
    let result = result
        .unwrap()
        .expect("replacement must cancel the actual callable before disposal")
        .unwrap();
    let result = result.unwrap();
    assert_eq!(
        result.details.as_ref().unwrap()["cells"][0]["status"],
        "error",
        "{result:?}"
    );
    let listed = (tool.execute)(ToolCall {
        id: "list-after-dispose",
        params: json!({"action":"list"}),
        signal: AbortSignal::default(),
        on_update: None,
        context: None,
    })
    .await
    .unwrap();
    assert!(listed.details.is_some());
    let rejected = (tool.execute)(ToolCall {
        id: "run-after-dispose",
        params: json!({"language":"js","code":"42","summary":"reject stale session"}),
        signal: AbortSignal::default(),
        on_update: None,
        context: None,
    })
    .await
    .unwrap_err();
    assert!(rejected.to_string().contains("disposed"));
}

fn capacity_tool(
    settings: maho_codemode::config::settings::CodemodeSettings,
    max_detached_cells: usize,
) -> maho_tools::definition::ToolDefinition {
    use maho_codemode::tool::detached_cell_manager::DetachedCellManagerOptions;
    let (admitted, _admitted) = tokio::sync::mpsc::unbounded_channel();
    let (host, _host) = tokio::sync::mpsc::unbounded_channel();
    let kernel = Arc::new(CapacityKernel {
        admitted,
        pending: Mutex::new(HashMap::new()),
    });
    let cells = Arc::new(Mutex::new(EvalDetachedCellManager::new(
        DetachedCellManagerOptions {
            max_detached_cells,
            ..Default::default()
        },
    )));
    create_eval_tool(Arc::new(CreateEvalToolOptions {
        completion_handles: Arc::new(Default::default()),
        eval_handle_host: None,
        owner_session_id: None,
        kernel_manager: Arc::new(CapacityManager(kernel)),
        executor: Arc::new(Executor(host)),
        list_tools: None,
        complete: None,
        settings,
        artifacts_dir: None,
        image_sdk: Arc::new(Images),
        cell_manager: cells,
        on_cell_settled: None,
        prompt: Default::default(),
        runtimes: HashMap::new(),
        mode: "print".into(),
        active_kernel_preludes: None,
        renderer_lookup: None,
    }))
    .expect("eval tool")
}

#[test]
fn description_teaches_resolved_run_budget_and_detached_capacity() {
    let settings = maho_codemode::config::settings::CodemodeSettings {
        run_budget_seconds: 42.0,
        ..Default::default()
    };
    let tool = capacity_tool(settings, 4);
    assert!(
        tool.description.contains("capped at 42s"),
        "{}",
        tool.description
    );
    assert!(
        tool.description
            .contains("up to 4 background cells per session"),
        "{}",
        tool.description
    );
}

struct InstallManager(Arc<JavaScriptKernel>, Arc<JsEnvironments>);
impl EvalKernelManager for InstallManager {
    fn js_environments(&self) -> Option<Arc<JsEnvironments>> {
        Some(self.1.clone())
    }
    fn get_kernel(&self, _: EvalLanguage) -> EvalKernelFuture<'_, Arc<dyn EvalKernel>> {
        Box::pin(async { Ok(self.0.clone() as Arc<dyn EvalKernel>) })
    }
}

/// Esc in the terminal UI: the agent aborts its turn while `%bun add` waits for a registry that
/// never answers. The installer holds the connection, so its end closes it.
#[tokio::test]
async fn aborting_the_turn_ends_the_package_installer() {
    use maho_agent::{Agent, AgentOptions, AgentPromptInput, PartialAgentState};
    use tokio::io::AsyncReadExt;
    let limit = Duration::from_secs(30);
    let root = tempfile::tempdir().expect("root");
    let registry = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("registry");
    let address = registry.local_addr().expect("address");
    let mut env = maho_support::utf8_env();
    env.insert("BUN_CONFIG_REGISTRY".into(), format!("http://{address}/"));
    env.insert(
        "BUN_INSTALL_CACHE_DIR".into(),
        root.path().join("cache").to_string_lossy().into_owned(),
    );
    let kernel = Arc::new(
        JavaScriptKernel::start(root.path(), "aborted-install", 4, None)
            .await
            .expect("kernel"),
    );
    let environments = Arc::new(JsEnvironments::new(JsEnvironmentsOptions {
        artifacts_dir: root.path().join("artifacts"),
        cwd: root.path().into(),
        runtime: "bun".into(),
        env,
        non_utf8_env: Vec::new(),
        settings: Default::default(),
    }));
    let (calls, _host_calls) = tokio::sync::mpsc::unbounded_channel();
    let options = CreateEvalToolOptions::new(
        Arc::new(InstallManager(kernel.clone(), environments)),
        Arc::new(Executor(calls)),
        Arc::new(Mutex::new(EvalDetachedCellManager::new(Default::default()))),
        Arc::new(Images),
    );
    let tool = create_eval_tool(Arc::new(options)).expect("eval tool");
    let model = json!({"id":"mock","name":"mock","api":"openai-responses","provider":"openai","baseUrl":"https://example.invalid","reasoning":false,"input":["text"],"cost":{"input":0.0,"output":0.0,"cacheRead":0.0,"cacheWrite":0.0},"contextWindow":8192,"maxTokens":2048});
    let call = json!({"role":"assistant","api":"openai-responses","provider":"openai","model":"mock","timestamp":1,"stopReason":"toolUse","usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0.0,"output":0.0,"cacheRead":0.0,"cacheWrite":0.0,"total":0.0}},
        "content":[{"type":"toolCall","id":"call-1","name":"eval","arguments":{"language":"js","summary":"install","code":"%bun add fixture"}}]});
    let call: maho_ai::types::AssistantMessage = serde_json::from_value(call).expect("call");
    let agent = Arc::new(Agent::new(AgentOptions {
        initial_state: Some(PartialAgentState {
            model: Some(serde_json::from_value(model).expect("model")),
            tools: Some(vec![
                maho_tools::tool_definition_wrapper::wrap_tool_definition(tool, None, None),
            ]),
            ..Default::default()
        }),
        stream_fn: Some(Arc::new(move |_, _, _| {
            let stream = maho_ai::utils::event_stream::AssistantMessageEventStream::assistant();
            stream.push(maho_ai::types::AssistantMessageEvent::Done {
                reason: maho_ai::types::DoneReason::ToolUse,
                message: call.clone(),
            });
            stream
        })),
        ..Default::default()
    }));
    let runner = agent.clone();
    let turn = tokio::spawn(async move { runner.prompt(AgentPromptInput::text("run")).await });
    let (mut installer, _) = tokio::time::timeout(limit, registry.accept())
        .await
        .expect("installer started")
        .expect("connection");
    agent.abort(None);
    tokio::time::timeout(limit, turn)
        .await
        .expect("turn ended")
        .expect("join");
    // What is left of the request, then the end of the connection (Windows may reset it).
    let _reset = tokio::time::timeout(limit, installer.read_to_end(&mut Vec::new()))
        .await
        .expect("installer ended");
    kernel.close().await.expect("close kernel");
}
