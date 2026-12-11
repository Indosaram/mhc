use maho_codemode::bridges::{
    agent_bridge::*, output_bridge::OutputExecuteTool, schema_bridge::EvalSchemaToolInfo,
};
use maho_ext_api::{AgentToolResult, ExecuteToolFuture, ExecuteToolOptions};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

struct Fixture {
    result: AgentToolResult,
    available: bool,
    calls: Mutex<Vec<Value>>,
}
impl OutputExecuteTool for Fixture {
    fn is_tool_available(&self, _: &str) -> Option<bool> {
        Some(self.available)
    }
    fn execute_tool<'a>(
        &'a self,
        _: &'a str,
        params: Value,
        options: ExecuteToolOptions,
    ) -> ExecuteToolFuture<'a> {
        Box::pin(async move {
            self.calls
                .lock()
                .expect("fixture call recorder poisoned")
                .push(params);
            if let Some(update) = options.on_update {
                update(self.result.clone());
            }
            Ok(self.result.clone())
        })
    }
}
fn fixture(text: &str, details: Value) -> Fixture {
    let mut result = AgentToolResult::text(text);
    result.details = details;
    Fixture {
        result,
        available: true,
        calls: Mutex::new(vec![]),
    }
}

#[tokio::test]
async fn isolation_cache_is_shared_by_executor_not_cell() {
    let executor: Arc<dyn OutputExecuteTool> = Arc::new(fixture("ok", json!({})));
    let bridge = AgentBridge::for_executor(&executor);
    let next = AgentBridge::for_executor(&executor);
    assert!(Arc::ptr_eq(&bridge, &next));
    let other: Arc<dyn OutputExecuteTool> = Arc::new(fixture("ok", json!({})));
    assert!(!Arc::ptr_eq(&bridge, &AgentBridge::for_executor(&other)));
    let owner = Arc::downgrade(&executor);
    drop(executor);
    assert!(
        owner.upgrade().is_none(),
        "capability cache must not retain executor"
    );
}
async fn invoke(args: Value, fixture: &Fixture) -> Result<Value, AgentBridgeError> {
    invoke_with(args, fixture, None, None).await
}
async fn invoke_with(
    args: Value,
    fixture: &Fixture,
    tools: Option<&[EvalSchemaToolInfo]>,
    emit_status: Option<AgentStatusEmitter>,
) -> Result<Value, AgentBridgeError> {
    AgentBridge::default()
        .run(
            &args,
            AgentBridgeOptions {
                call_id: "call",
                task_tool_name: "task",
                executor: fixture,
                tools,
                execute_options: ExecuteToolOptions::default(),
                emit_status,
            },
        )
        .await
}
/// A `task` tool whose schema lists exactly `properties`.
fn task_schema(properties: &[&str]) -> Vec<EvalSchemaToolInfo> {
    let properties = properties
        .iter()
        .map(|name| ((*name).to_owned(), json!({})))
        .collect::<serde_json::Map<_, _>>();
    vec![EvalSchemaToolInfo {
        name: "task".into(),
        exposure: None,
        eval_only: None,
        description: None,
        parameters: Some(json!({"properties": properties})),
        kernel_prelude: None,
    }]
}

#[tokio::test]
async fn given_agent_options_when_bridged_then_the_task_tool_gets_its_canonical_argument_names() {
    let fixture = fixture("ok", json!({}));
    let tools = task_schema(&["task", "agent", "background", "model", "name"]);
    invoke_with(
        json!({"prompt":"p","agent":"explore","label":"L","model":"m/x"}),
        &fixture,
        Some(&tools),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        fixture.calls.lock().unwrap()[0],
        json!({"task":"p","background":false,"agent":"explore","model":"m/x","name":"L"})
    );
}

#[tokio::test]
async fn given_no_tools_in_schema_when_tools_requested_then_dropped_with_one_warning() {
    let fixture = fixture("ok", json!({}));
    let tools = task_schema(&["task", "agent", "background", "model", "name"]);
    let events = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&events);
    invoke_with(
        json!({"prompt":"p","tools":["a"]}),
        &fixture,
        Some(&tools),
        Some(Arc::new(move |event| seen.lock().unwrap().push(event))),
    )
    .await
    .unwrap();
    assert!(fixture.calls.lock().unwrap()[0].get("tools").is_none());
    let warnings = events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|event| event["warning"].as_str().map(str::to_owned))
        .collect::<Vec<_>>();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("tools"), "{}", warnings[0]);
}

#[tokio::test]
async fn given_a_task_id_and_epoch_when_a_handle_is_requested_then_any_task_id_shape_is_accepted() {
    let value = invoke(
        json!({"prompt":"p","handle":true}),
        &fixture("started", json!({"task_id":"FixBug-2","run_epoch":1})),
    )
    .await
    .unwrap();
    assert_eq!(value["id"], "FixBug-2");
    assert_eq!(value["handle"], "agent://FixBug-2");
    assert_eq!(value["run_epoch"], 1);
    for details in [
        json!({"task_id":"bad id!","run_epoch":1}),
        json!({"task_id":"FixBug-2","run_epoch":0}),
    ] {
        assert_eq!(
            invoke(json!({"prompt":"p","handle":true}), &fixture("x", details))
                .await
                .unwrap_err()
                .code(),
            Some("invalid_task_handle")
        );
    }
}

#[tokio::test]
async fn given_a_final_answer_in_details_when_a_schema_is_set_then_data_is_parsed_from_it() {
    let fixture = fixture(
        "<task-result id=\"T\" status=\"completed\">\n{\"a\":1}\n</task-result>",
        json!({"task_id":"T","run_epoch":1,"result":"{\"a\":1}","status":"completed"}),
    );
    let value = invoke(json!({"prompt":"p","schema":{}}), &fixture)
        .await
        .unwrap();
    assert_eq!(value["data"], json!({"a":1}));
    assert_eq!(value["text"], "{\"a\":1}");
}

#[tokio::test]
async fn schema_mapping_and_json_parsing() {
    let fixture = fixture("{\"answer\":42}", json!({}));
    let value = invoke(json!({"prompt":"solve","agent":"reviewer","model":"slow","label":"lane","schema":{"type":"object"}}), &fixture).await.unwrap();
    assert_eq!(value["data"], json!({"answer":42}));
    assert_eq!(
        fixture.calls.lock().unwrap()[0],
        json!({"task":"solve\n\nRespond ONLY with JSON matching this JSON-Schema:\n{\"type\":\"object\"}","agent":"reviewer","model":"slow","name":"lane","background":false})
    );
}
#[tokio::test]
async fn invalid_arguments_never_execute() {
    let fixture = fixture("unused", json!({}));
    for args in [
        json!({}),
        json!({"prompt":""}),
        json!({"prompt":"x","extra":true}),
    ] {
        assert!(matches!(
            invoke(args, &fixture).await,
            Err(AgentBridgeError::Arguments(_))
        ));
    }
    assert!(fixture.calls.lock().unwrap().is_empty());
}
#[tokio::test]
async fn unavailable_never_executes() {
    let mut fixture = fixture("unused", json!({}));
    fixture.available = false;
    assert!(matches!(
        invoke(json!({"prompt":"x"}), &fixture).await,
        Err(AgentBridgeError::Unavailable(_))
    ));
    assert!(fixture.calls.lock().unwrap().is_empty());
}
#[tokio::test]
async fn valid_handle_comes_from_details_not_prose() {
    let fixture = fixture("st_deadbeef", json!({"task_id":"st_123abc","run_epoch":3}));
    let value = invoke(json!({"prompt":"x","handle":true}), &fixture)
        .await
        .unwrap();
    assert_eq!(value["handle"], "agent://st_123abc");
    assert_eq!(value["run_epoch"], 3);
}
#[tokio::test]
async fn integral_float_epoch_preserves_valid_task_handle() {
    for epoch in [json!(1.0), json!(3.0)] {
        let fixture = fixture("ok", json!({"task_id":"st_ab","run_epoch":epoch}));
        let value = invoke(json!({"prompt":"x","handle":true}), &fixture)
            .await
            .unwrap();
        assert_eq!(value["handle"], "agent://st_ab");
        assert_eq!(value["run_epoch"], epoch);
    }
    for epoch in [json!(-1.0), json!(0.5), json!(0.0)] {
        assert_eq!(
            invoke(
                json!({"prompt":"x","handle":true}),
                &fixture("ok", json!({"task_id":"st_ab","run_epoch":epoch}))
            )
            .await
            .unwrap_err()
            .code(),
            Some("invalid_task_handle")
        );
    }
}
#[tokio::test]
async fn invalid_handle_and_task_error_rejected() {
    for details in [
        json!({}),
        json!({"task_id":"bad id!","run_epoch":1}),
        json!({"task_id":"st_ab","run_epoch":-1}),
        json!({"task_id":"st_ab","run_epoch":1,"isError":true}),
    ] {
        assert_eq!(
            invoke(
                json!({"prompt":"x","handle":true}),
                &fixture("st_ab", details)
            )
            .await
            .unwrap_err()
            .code(),
            Some("invalid_task_handle")
        );
    }
}
#[tokio::test]
async fn unapplied_foreground_isolation_fails_but_handle_preserves_it() {
    let fixture = fixture(
        "{}",
        json!({"task_id":"st_ab","run_epoch":1,"isolation":{"changes_applied":false,"patch_path":"/artifact/task.patch"}}),
    );
    assert_eq!(
        invoke(json!({"prompt":"x"}), &fixture)
            .await
            .unwrap_err()
            .code(),
        Some("isolation_not_applied")
    );
    assert_eq!(
        invoke(json!({"prompt":"x","handle":true}), &fixture)
            .await
            .unwrap()["details"]["isolation"]["changes_applied"],
        false
    );
}
#[tokio::test]
async fn advertised_isolation_and_progress_forwarded() {
    let fixture = fixture(
        "ok",
        json!({"task_id":"st_ab","status":"completed","subagent_type":"reviewer"}),
    );
    let tools = task_schema(&["isolated", "apply", "merge"]);
    let events = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&events);
    AgentBridge::default()
        .run(
            &json!({"prompt":"x","isolated":true,"apply":false,"merge":true}),
            AgentBridgeOptions {
                call_id: "call",
                task_tool_name: "task",
                executor: &fixture,
                tools: Some(&tools),
                execute_options: ExecuteToolOptions::default(),
                emit_status: Some(Arc::new(move |event| seen.lock().unwrap().push(event))),
            },
        )
        .await
        .unwrap();
    assert_eq!(fixture.calls.lock().unwrap()[0]["merge"], "branch");
    assert_eq!(
        events.lock().unwrap()[0],
        json!({"op":"agent","id":"st_ab","status":"completed","agent":"reviewer"})
    );
}
#[tokio::test]
async fn malformed_json_is_data_not_exception() {
    assert!(
        invoke(
            json!({"prompt":"x","schema":{}}),
            &fixture("not json", json!({}))
        )
        .await
        .unwrap()["parseError"]
            .is_string()
    );
}

/// RevTask #4: a foreground `agent()` asks the task tool not to promote the run when its schema
/// offers `promote`; a handle call does not.
#[tokio::test]
async fn given_a_promote_parameter_when_bridged_in_the_foreground_then_promotion_is_switched_off() {
    let fixture = fixture("ok", json!({"task_id":"T","run_epoch":1}));
    let tools = task_schema(&["task", "background", "promote"]);
    invoke_with(json!({"prompt":"p"}), &fixture, Some(&tools), None)
        .await
        .unwrap();
    invoke_with(
        json!({"prompt":"p","handle":true}),
        &fixture,
        Some(&tools),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        *fixture.calls.lock().unwrap(),
        [
            json!({"task":"p","background":false,"promote":false}),
            json!({"task":"p","background":true})
        ]
    );
}

/// RevTask #4: a promotion notice is never returned as the child's answer.
#[tokio::test]
async fn given_a_promoted_foreground_run_when_bridged_then_the_notice_is_an_error_not_text() {
    let fixture = fixture(
        "Task T is still running and now continues in the background",
        json!({"task_id":"T","run_epoch":1,"promoted":["T"]}),
    );
    let error = invoke(json!({"prompt":"p","schema":{}}), &fixture)
        .await
        .unwrap_err();
    assert_eq!(error.code(), Some("task_promoted"));
}

#[tokio::test]
async fn forwards_requested_kernel_tool_names_and_still_denies_unknown_arguments() {
    let fixture = fixture("ok", json!({}));
    assert!(matches!(
        invoke(json!({"prompt":"x","extra":true}), &fixture).await,
        Err(AgentBridgeError::Arguments(_))
    ));
    let tools = task_schema(&["tools"]);
    let value = invoke_with(
        json!({"prompt":"x","tools":["lookup","pair"]}),
        &fixture,
        Some(&tools),
        None,
    )
    .await
    .unwrap();
    assert_eq!(value, json!({"text":"ok"}));
    assert_eq!(
        *fixture.calls.lock().unwrap(),
        [json!({"task":"x","background":false,"tools":["lookup","pair"]})]
    );
}

#[tokio::test]
async fn propagates_the_cell_abort_signal_to_task_execution() {
    struct Parked;
    impl OutputExecuteTool for Parked {
        fn is_tool_available(&self, _: &str) -> Option<bool> {
            Some(true)
        }
        fn execute_tool<'a>(
            &'a self,
            name: &'a str,
            _: Value,
            options: ExecuteToolOptions,
        ) -> ExecuteToolFuture<'a> {
            Box::pin(async move {
                let signal = options
                    .signal
                    .expect("cell signal reaches the task executor");
                signal.cancelled().await;
                Err(maho_ext_api::ExecuteToolError {
                    code: maho_ext_api::ExecuteToolErrorCode::Blocked,
                    tool_name: name.into(),
                    message: signal
                        .reason()
                        .map_or_else(|| "aborted".into(), |reason| reason.message),
                    active_tools: vec![],
                })
            })
        }
    }
    let controller = maho_ai::utils::abort::AbortController::new();
    let options = ExecuteToolOptions {
        signal: Some(controller.signal()),
        ..ExecuteToolOptions::default()
    };
    let bridge = AgentBridge::default();
    let prompt = json!({"prompt":"x"});
    let pending = bridge.run(
        &prompt,
        AgentBridgeOptions {
            call_id: "call",
            task_tool_name: "task",
            executor: &Parked,
            tools: None,
            execute_options: options,
            emit_status: None,
        },
    );
    tokio::pin!(pending);
    assert!(
        futures_poll_pending(&mut pending).await,
        "task execution parks on the cell signal"
    );
    controller.abort(Some(maho_ai::utils::abort::AbortReason::new(
        "AbortError",
        "cancelled by caller",
    )));
    let error = tokio::time::timeout(std::time::Duration::from_secs(5), pending)
        .await
        .expect("bounded")
        .expect_err("aborted");
    assert!(error.to_string().contains("cancelled by caller"), "{error}");
}

/// One poll: true when the future has not completed yet.
async fn futures_poll_pending<F: std::future::Future + Unpin>(future: &mut F) -> bool {
    std::future::poll_fn(|context| {
        std::task::Poll::Ready(std::pin::Pin::new(&mut *future).poll(context).is_pending())
    })
    .await
}

// typebox 1.3.34 `Errors` summaries captured at senpi 903b8336 (agent-bridge.ts parseAgentArgs).
#[tokio::test]
async fn invalid_arguments_report_typebox_errors_in_order() {
    let fixture = fixture("unused", json!({}));
    for (args, summary) in [
        (json!({}), "/ must have required properties prompt"),
        (
            json!({"prompt":"x","merge":"x"}),
            "/merge must be boolean; /merge must be equal to constant; /merge must be equal to constant; /merge must match a schema in anyOf",
        ),
        (
            json!({"prompt":1,"agent":"","model":"","label":1,"handle":"y","extra":2}),
            "/extra schema is false; / must not have additional properties; /prompt must be string; /agent must not have fewer than 1 characters; /model must not have fewer than 1 characters; /label must be string; /handle must be boolean",
        ),
        (json!({"prompt":"x","tools":"a"}), "/tools must be array"),
    ] {
        let error = invoke(args, &fixture).await.expect_err("invalid arguments");
        assert_eq!(
            error.to_string(),
            format!("agent() received invalid arguments: {summary}")
        );
    }
    assert!(fixture.calls.lock().unwrap().is_empty());
}
