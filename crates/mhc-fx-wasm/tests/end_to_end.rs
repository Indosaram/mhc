//! End-to-end integration tests for `mhc-fx-wasm` + `mhc-hand`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use mhc_fx_wasm::provider::{
    AssistantTurn, BoxFuture, ChatMessage, ModelConfig, ModelProvider, TokenUsage, ToolCallSpec,
    ToolDefinitionSpec,
};
use mhc_fx_wasm::{FxEngineHost, FxEngineOptions, compute_excluded_tools};
use mhc_hand::{HandConfig, HandExecutor};
use serde_json::{Value, json};
use tokio::sync::mpsc;

struct ScriptedProvider {
    step: AtomicUsize,
}

impl ModelProvider for ScriptedProvider {
    fn complete_turn(
        &self,
        _model: ModelConfig,
        _system_prompt: String,
        _messages: Vec<ChatMessage>,
        _tools: Vec<ToolDefinitionSpec>,
    ) -> BoxFuture<'static, Result<AssistantTurn, String>> {
        let idx = self.step.fetch_add(1, Ordering::SeqCst);
        let turn = match idx {
            0 => AssistantTurn {
                text: String::new(),
                tool_calls: vec![ToolCallSpec {
                    id: "call-work-1".to_owned(),
                    name: "supervisor_submit_work".to_owned(),
                    arguments: json!({
                        "title": "Build WASM lane worker",
                        "requirements": ["Compile mhc-fx-wasm to wasm32-unknown-unknown"],
                        "worker": "mhc"
                    }),
                }],
                usage: TokenUsage { input: 10, output: 5 },
            },
            1 => AssistantTurn {
                text: "Admitted goal-wasm-1.".to_owned(),
                tool_calls: Vec::new(),
                usage: TokenUsage { input: 12, output: 6 },
            },
            2 => AssistantTurn {
                text: String::new(),
                tool_calls: vec![
                    ToolCallSpec {
                        id: "call-write-1".to_owned(),
                        name: "write".to_owned(),
                        arguments: json!({
                            "path": "hello.txt",
                            "content": "wasm-brain-to-hand\n"
                        }),
                    },
                    ToolCallSpec {
                        id: "call-ask-1".to_owned(),
                        name: "ask_user_question".to_owned(),
                        arguments: json!({
                            "question": "Proceed with verification?"
                        }),
                    },
                ],
                usage: TokenUsage { input: 15, output: 8 },
            },
            3 => AssistantTurn {
                text: String::new(),
                tool_calls: vec![ToolCallSpec {
                    id: "call-bash-1".to_owned(),
                    name: "bash".to_owned(),
                    arguments: json!({ "command": "cat hello.txt" }),
                }],
                usage: TokenUsage { input: 18, output: 6 },
            },
            _ => AssistantTurn {
                text: "Verified: wasm-brain-to-hand".to_owned(),
                tool_calls: Vec::new(),
                usage: TokenUsage { input: 20, output: 7 },
            },
        };
        Box::pin(async move { Ok(turn) })
    }
}

#[test]
fn decision_and_ingest_contexts_exclude_all_effect_tools() {
    let decision_ctx = [
        ("memory_write".to_owned(), "deny".to_owned()),
        (
            "tools_exclude".to_owned(),
            "bash,edit,write,create_goal,update_goal,omo_browser_bridge".to_owned(),
        ),
    ]
    .into_iter()
    .collect();
    let excluded = compute_excluded_tools(&decision_ctx);
    for forbidden in ["bash", "edit", "write", "apply_patch", "eval", "create_goal"] {
        assert!(excluded.contains(forbidden), "missing exclusion for {forbidden}");
    }

    let ingest_ctx = [("effect_tools".to_owned(), "deny".to_owned())]
        .into_iter()
        .collect();
    let ingest_excluded = compute_excluded_tools(&ingest_ctx);
    for forbidden in ["bash", "edit", "write", "computer"] {
        assert!(ingest_excluded.contains(forbidden));
    }
}

#[tokio::test]
async fn conversation_work_tool_and_lane_hand_relay_execute_end_to_end() {
    let sandbox_dir = tempfile::tempdir().expect("tempdir");
    let hand = Arc::new(HandExecutor::new(HandConfig::new(sandbox_dir.path())).expect("hand"));

    let states: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let states_sink = states.clone();

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();
    let options = FxEngineOptions {
        provider: Some(Arc::new(ScriptedProvider {
            step: AtomicUsize::new(0),
        })),
        state_sink: Some(Arc::new(move |payload: Value| {
            if let Some(s) = payload.get("state").and_then(Value::as_str) {
                states_sink.lock().expect("lock").push(s.to_owned());
            }
        })),
        ..FxEngineOptions::default()
    };

    let host = FxEngineHost::new(
        Arc::new(move |val: Value| {
            let _ = out_tx.send(val);
        }),
        options,
    );

    host.ingest_record(json!({"id": "1", "type": "get_protocol_info"}));
    let info = out_rx.recv().await.expect("protocol info");
    assert_eq!(info["success"], true);
    assert_eq!(info["data"]["mode"], "multi");

    host.ingest_record(json!({
        "id": "2",
        "type": "set_client_info",
        "width": 120,
        "capabilities": ["extension_events"]
    }));
    let _ = out_rx.recv().await.expect("set_client_info");

    host.ingest_record(json!({
        "id": "3",
        "type": "open_session",
        "cwd": "/workspace",
        "durableSessionId": "conv-uuid-1",
        "context": {
            "supervisor_tools": "work",
            "memory_write": "deny",
            "tools_exclude": "bash,edit,write,ask_user_question"
        }
    }));
    let mut conv_handle = String::new();
    while let Some(ev) = out_rx.recv().await {
        if ev["command"] == "open_session" {
            assert_eq!(ev["data"]["state"]["sessionId"], "conv-uuid-1");
            conv_handle = ev["data"]["sessionId"].as_str().expect("handle").to_owned();
            break;
        }
    }

    host.ingest_record(json!({
        "id": "4",
        "type": "prompt",
        "sessionId": conv_handle,
        "message": "Submit WASM build work"
    }));

    let mut conv_settled = false;
    while let Some(ev) = out_rx.recv().await {
        if ev["type"] == "extension_event" && ev["name"] == "supervisor.work_request" {
            assert_eq!(ev["sessionId"], conv_handle);
            assert_eq!(ev["data"]["sessionId"], "conv-uuid-1");
            let req_id = ev["data"]["requestId"].as_str().expect("req_id").to_owned();
            host.ingest_record(json!({
                "id": "5",
                "type": "extension_request",
                "sessionId": conv_handle,
                "name": "supervisor.work_reply",
                "data": {
                    "requestId": req_id,
                    "ok": true,
                    "result": { "goalId": "goal-wasm-1", "status": "admitted" }
                }
            }));
        } else if ev["type"] == "agent_settled" && ev["sessionId"] == conv_handle {
            conv_settled = true;
            break;
        }
    }
    assert!(conv_settled);

    host.ingest_record(json!({
        "id": "6",
        "type": "open_session",
        "cwd": "/workspace",
        "durableSessionId": "lane-uuid-1",
        "context": { "ferryx_role": "lane_worker" }
    }));
    let mut lane_handle = String::new();
    while let Some(ev) = out_rx.recv().await {
        if ev["command"] == "open_session" {
            lane_handle = ev["data"]["sessionId"].as_str().expect("handle").to_owned();
            break;
        }
    }

    host.ingest_record(json!({
        "id": "7",
        "type": "prompt",
        "sessionId": lane_handle,
        "message": "Write hello.txt, confirm with owner, then cat hello.txt"
    }));

    let mut final_text = String::new();
    while let Some(ev) = out_rx.recv().await {
        if ev["type"] == "machine_op" {
            let hand_reply = hand.handle_record(&ev).await;
            host.ingest_record(hand_reply);
        } else if ev["type"] == "extension_ui_request" && ev["method"] == "question" {
            let ui_id = ev["id"].as_str().expect("ui_id").to_owned();
            host.ingest_record(json!({
                "type": "extension_ui_response",
                "id": ui_id,
                "value": "yes"
            }));
        } else if ev["type"] == "message_end" && ev["sessionId"] == lane_handle {
            if let Some(parts) = ev["message"]["content"].as_array() {
                for p in parts {
                    if p["type"] == "text"
                        && let Some(t) = p["text"].as_str()
                    {
                        final_text = t.to_owned();
                    }
                }
            }
        } else if ev["type"] == "agent_settled" && ev["sessionId"] == lane_handle {
            break;
        }
    }

    assert_eq!(final_text, "Verified: wasm-brain-to-hand");
    let on_disk = std::fs::read_to_string(sandbox_dir.path().join("hello.txt")).expect("hello.txt");
    assert_eq!(on_disk, "wasm-brain-to-hand\n");

    let recorded_states = states.lock().expect("lock").clone();
    assert!(recorded_states.contains(&"working".to_owned()));
    assert!(recorded_states.contains(&"blocked".to_owned()));
    assert_eq!(recorded_states.last().map(String::as_str), Some("idle"));
}
