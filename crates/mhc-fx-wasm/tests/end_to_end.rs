//! End-to-end integration tests for `mhc-fx-wasm` (`maho-agent` + `maho-ai`) + `mhc-hand`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use maho_agent::StreamFn;
use maho_ai::types::{
    AssistantMessage, AssistantMessageEvent, AssistantMessageEventStream, ContentBlock, DoneReason,
    Model, StopReason, TextContent, ToolCall,
};
use maho_ai::utils::lazy::setup_error_message;
use mhc_fx_wasm::{FxEngineHost, FxEngineOptions, compute_excluded_tools};
#[cfg(unix)]
use mhc_hand::{HandConfig, HandExecutor};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

fn make_assistant(model: &Model, blocks: Vec<ContentBlock>, stop: StopReason) -> AssistantMessage {
    let mut msg = setup_error_message(model, "");
    msg.error_message = None;
    msg.stop_reason = stop;
    msg.content = blocks;
    msg
}

fn tool_call_block(id: &str, name: &str, args: Value) -> ContentBlock {
    let map = args.as_object().cloned().unwrap_or_else(Map::new);
    ContentBlock::ToolCall(ToolCall {
        id: id.to_owned(),
        name: name.to_owned(),
        arguments: map,
        incomplete: None,
        error_message: None,
        thought_signature: None,
        namespace: None,
    })
}

#[cfg(unix)]
fn scripted_stream_fn() -> StreamFn {
    let step = Arc::new(AtomicUsize::new(0));
    Arc::new(move |model, _context, _opts| {
        let idx = step.fetch_add(1, Ordering::SeqCst);
        let stream = AssistantMessageEventStream::with_capture_blocks(true);
        let pending = make_assistant(model, Vec::new(), StopReason::Pending);
        stream.push(AssistantMessageEvent::Start { partial: pending });

        match idx {
            0 => {
                let msg = make_assistant(
                    model,
                    vec![tool_call_block(
                        "call-work-1",
                        "supervisor_submit_work",
                        json!({
                            "title": "Build WASM lane worker",
                            "requirements": ["Compile mhc-fx-wasm to wasm32-unknown-unknown"],
                            "worker": "mhc"
                        }),
                    )],
                    StopReason::ToolUse,
                );
                stream.push(AssistantMessageEvent::Done {
                    reason: DoneReason::ToolUse,
                    message: msg.clone(),
                });
                stream.end(Some(msg));
            }
            1 => {
                let text = "Admitted goal-wasm-1.".to_owned();
                let msg = make_assistant(
                    model,
                    vec![ContentBlock::Text(TextContent {
                        text: text.clone(),
                        ..Default::default()
                    })],
                    StopReason::Stop,
                );
                stream.push(AssistantMessageEvent::TextDelta {
                    content_index: 0,
                    delta: text,
                    partial: msg.clone(),
                });
                stream.push(AssistantMessageEvent::Done {
                    reason: DoneReason::Stop,
                    message: msg.clone(),
                });
                stream.end(Some(msg));
            }
            2 => {
                let msg = make_assistant(
                    model,
                    vec![
                        tool_call_block(
                            "call-write-1",
                            "write",
                            json!({
                                "path": "hello.txt",
                                "content": "wasm-brain-to-hand\n"
                            }),
                        ),
                        tool_call_block(
                            "call-ask-1",
                            "ask_user_question",
                            json!({
                                "question": "Proceed with verification?"
                            }),
                        ),
                    ],
                    StopReason::ToolUse,
                );
                stream.push(AssistantMessageEvent::Done {
                    reason: DoneReason::ToolUse,
                    message: msg.clone(),
                });
                stream.end(Some(msg));
            }
            3 => {
                let msg = make_assistant(
                    model,
                    vec![tool_call_block(
                        "call-bash-1",
                        "bash",
                        json!({ "command": "cat hello.txt" }),
                    )],
                    StopReason::ToolUse,
                );
                stream.push(AssistantMessageEvent::Done {
                    reason: DoneReason::ToolUse,
                    message: msg.clone(),
                });
                stream.end(Some(msg));
            }
            _ => {
                let text = "Verified: wasm-brain-to-hand".to_owned();
                let msg = make_assistant(
                    model,
                    vec![ContentBlock::Text(TextContent {
                        text: text.clone(),
                        ..Default::default()
                    })],
                    StopReason::Stop,
                );
                stream.push(AssistantMessageEvent::TextDelta {
                    content_index: 0,
                    delta: text,
                    partial: msg.clone(),
                });
                stream.push(AssistantMessageEvent::Done {
                    reason: DoneReason::Stop,
                    message: msg.clone(),
                });
                stream.end(Some(msg));
            }
        }
        stream
    })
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
    for forbidden in [
        "bash",
        "edit",
        "write",
        "apply_patch",
        "eval",
        "create_goal",
    ] {
        assert!(
            excluded.contains(forbidden),
            "missing exclusion for {forbidden}"
        );
    }

    let ingest_ctx = [("effect_tools".to_owned(), "deny".to_owned())]
        .into_iter()
        .collect();
    let ingest_excluded = compute_excluded_tools(&ingest_ctx);
    for forbidden in ["bash", "edit", "write", "computer"] {
        assert!(ingest_excluded.contains(forbidden));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn conversation_work_tool_and_lane_hand_relay_execute_end_to_end() {
    let workspace_dir = tempfile::tempdir().expect("tempdir");
    let hand = Arc::new(HandExecutor::new(HandConfig::new(workspace_dir.path())).expect("hand"));

    let states: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let states_sink = states.clone();

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();
    let options = FxEngineOptions {
        stream_fn: Some(scripted_stream_fn()),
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
    let mut saw_stream_update = false;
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
        } else if ev["type"] == "message_update" && ev["sessionId"] == conv_handle {
            saw_stream_update = true;
        } else if ev["type"] == "agent_settled" && ev["sessionId"] == conv_handle {
            conv_settled = true;
            break;
        }
    }
    assert!(conv_settled);
    assert!(
        saw_stream_update,
        "maho-agent must forward real-time message_update events"
    );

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
    let on_disk =
        std::fs::read_to_string(workspace_dir.path().join("hello.txt")).expect("hello.txt");
    assert_eq!(on_disk, "wasm-brain-to-hand\n");

    let recorded_states = states.lock().expect("lock").clone();
    assert!(recorded_states.contains(&"working".to_owned()));
    assert!(recorded_states.contains(&"blocked".to_owned()));
    assert_eq!(recorded_states.last().map(String::as_str), Some("idle"));
}

#[tokio::test]
async fn abort_cancels_remote_hand_and_cleans_relay_pending_and_isolates_owner_memory() {
    let step = Arc::new(AtomicUsize::new(0));
    let stream_fn: StreamFn = Arc::new(move |model, _ctx, _opts| {
        let idx = step.fetch_add(1, Ordering::SeqCst);
        let stream = AssistantMessageEventStream::with_capture_blocks(true);
        if idx == 0 {
            let text = "Noted preference A.".to_owned();
            let msg = make_assistant(
                model,
                vec![ContentBlock::Text(TextContent {
                    text,
                    ..Default::default()
                })],
                StopReason::Stop,
            );
            stream.push(AssistantMessageEvent::Done {
                reason: DoneReason::Stop,
                message: msg.clone(),
            });
            stream.end(Some(msg));
        } else {
            let msg = make_assistant(
                model,
                vec![tool_call_block(
                    "call-hang-1",
                    "bash",
                    json!({ "command": "sleep 30" }),
                )],
                StopReason::ToolUse,
            );
            stream.push(AssistantMessageEvent::Done {
                reason: DoneReason::ToolUse,
                message: msg.clone(),
            });
            stream.end(Some(msg));
        }
        stream
    });

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();
    let host = FxEngineHost::new(
        Arc::new(move |val: Value| {
            let _ = out_tx.send(val);
        }),
        FxEngineOptions {
            stream_fn: Some(stream_fn),
            ..FxEngineOptions::default()
        },
    );

    // Open session A and ingest a memory turn.
    host.ingest_record(json!({
        "id": "open-a",
        "type": "open_session",
        "durableSessionId": "durable-sess-a"
    }));
    let mut handle_a = String::new();
    while let Some(ev) = out_rx.recv().await {
        if ev["id"] == "open-a" {
            handle_a = ev["data"]["sessionId"]
                .as_str()
                .expect("handle_a")
                .to_owned();
            break;
        }
    }
    host.ingest_record(json!({
        "id": "prompt-a",
        "type": "prompt",
        "sessionId": handle_a,
        "message": "Always use snake_case"
    }));
    while let Some(ev) = out_rx.recv().await {
        if ev["type"] == "agent_settled" && ev["sessionId"] == handle_a {
            break;
        }
    }

    // Fetch receipts on session A.
    host.ingest_record(json!({
        "id": "rcpt-a",
        "type": "extension_request",
        "sessionId": handle_a,
        "name": "memory_receipts"
    }));
    let mut rcpt_id_a = String::new();
    while let Some(ev) = out_rx.recv().await {
        if ev["id"] == "rcpt-a" {
            let arr = ev["data"]["receipts"].as_array().expect("receipts");
            assert_eq!(arr.len(), 1);
            rcpt_id_a = arr[0]["receiptId"].as_str().expect("receiptId").to_owned();
            break;
        }
    }

    // Open session B and verify it CANNOT read or forget session A's receipt.
    host.ingest_record(json!({
        "id": "open-b",
        "type": "open_session",
        "durableSessionId": "durable-sess-b"
    }));
    let mut handle_b = String::new();
    while let Some(ev) = out_rx.recv().await {
        if ev["id"] == "open-b" {
            handle_b = ev["data"]["sessionId"]
                .as_str()
                .expect("handle_b")
                .to_owned();
            break;
        }
    }

    host.ingest_record(json!({
        "id": "rcpt-b",
        "type": "extension_request",
        "sessionId": handle_b,
        "name": "memory_receipts"
    }));
    while let Some(ev) = out_rx.recv().await {
        if ev["id"] == "rcpt-b" {
            assert_eq!(
                ev["data"]["receipts"].as_array().expect("receipts").len(),
                0
            );
            break;
        }
    }

    host.ingest_record(json!({
        "id": "forget-cross",
        "type": "extension_request",
        "sessionId": handle_b,
        "name": "memory_forget",
        "data": { "receiptId": rcpt_id_a }
    }));
    while let Some(ev) = out_rx.recv().await {
        if ev["id"] == "forget-cross" {
            assert_eq!(ev["success"], false);
            assert_eq!(ev["code"], "memory_scope_violation");
            break;
        }
    }

    // Trigger a hanging remote bash tool call on session B, then abort and verify `machine_op_cancel`
    // is emitted and `relay_pending` drops back to 0 without leaking.
    host.ingest_record(json!({
        "id": "prompt-b",
        "type": "prompt",
        "sessionId": handle_b,
        "message": "Run long task"
    }));

    while let Some(ev) = out_rx.recv().await {
        if ev["type"] == "machine_op" {
            assert_eq!(host.pending_relay_count(), 1);
            host.ingest_record(json!({
                "id": "abort-b",
                "type": "abort",
                "sessionId": handle_b
            }));
            break;
        }
    }

    let mut saw_remote_cancel = false;
    let mut saw_settled = false;
    while !(saw_remote_cancel && saw_settled) {
        let ev = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
            .await
            .expect("abort events within 5s")
            .expect("channel open");
        if ev["type"] == "machine_op_cancel" {
            saw_remote_cancel = true;
        } else if ev["type"] == "agent_settled" && ev["sessionId"] == handle_b {
            saw_settled = true;
        }
    }
    assert_eq!(host.pending_relay_count(), 0);
}

#[tokio::test]
async fn memory_write_deny_preserves_multiturn_and_snapshot_roundtrip_restores_session() {
    let seen_roles = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let roles_clone = seen_roles.clone();
    let make_stream_fn = move || -> StreamFn {
        let roles = roles_clone.clone();
        Arc::new(move |model, ctx, _opts| {
            roles
                .lock()
                .expect("roles")
                .push(ctx.messages.iter().map(|m| m.role().to_owned()).collect());
            let stream = AssistantMessageEventStream::with_capture_blocks(true);
            let msg = make_assistant(
                model,
                vec![ContentBlock::Text(TextContent {
                    text: format!("turn-saw-{}", ctx.messages.len()),
                    ..Default::default()
                })],
                StopReason::Stop,
            );
            stream.push(AssistantMessageEvent::Done {
                reason: DoneReason::Stop,
                message: msg.clone(),
            });
            stream.end(Some(msg));
            stream
        })
    };

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();
    let host1 = FxEngineHost::new(
        Arc::new(move |val: Value| {
            let _ = out_tx.send(val);
        }),
        FxEngineOptions {
            stream_fn: Some(make_stream_fn()),
            ..FxEngineOptions::default()
        },
    );

    // Invalid context must be refused via `maho-rpc-proto::rpc_input_validation::session_context_error`.
    host1.ingest_record(json!({
        "id": "bad-ctx",
        "type": "open_session",
        "context": { "k": 123 }
    }));
    while let Some(ev) = out_rx.recv().await {
        if ev["id"] == "bad-ctx" {
            assert_eq!(ev["success"], false);
            assert_eq!(ev["code"], "invalid_session_context");
            break;
        }
    }

    // Open a `memory_write: "deny"` session and run 2 turns; turn 2 must still see turn 1's transcript.
    host1.ingest_record(json!({
        "id": "open-1",
        "type": "open_session",
        "durableSessionId": "durable-deny-1",
        "context": { "memory_write": "deny" }
    }));
    let mut handle1 = String::new();
    while let Some(ev) = out_rx.recv().await {
        if ev["id"] == "open-1" {
            handle1 = ev["data"]["sessionId"].as_str().expect("h1").to_owned();
            break;
        }
    }

    host1.ingest_record(json!({
        "id": "p1",
        "type": "prompt",
        "sessionId": handle1,
        "message": "First message"
    }));
    while let Some(ev) = out_rx.recv().await {
        if ev["type"] == "agent_settled" && ev["sessionId"] == handle1 {
            break;
        }
    }

    // Verify `get_state` reports 2 messages (user + assistant) and `memory_receipts` is empty.
    host1.ingest_record(json!({
        "id": "st1",
        "type": "get_state",
        "sessionId": handle1
    }));
    while let Some(ev) = out_rx.recv().await {
        if ev["id"] == "st1" {
            assert_eq!(ev["data"]["sessionId"], "durable-deny-1");
            assert_eq!(ev["data"]["messageCount"], 2);
            break;
        }
    }

    // Export durable snapshot from host1 and import into a brand-new host2 (simulating Worker cold restart).
    let snapshot = host1.export_snapshot().await.expect("export snapshot");
    let (out_tx2, mut out_rx2) = mpsc::unbounded_channel::<Value>();
    let host2 = FxEngineHost::new(
        Arc::new(move |val: Value| {
            let _ = out_tx2.send(val);
        }),
        FxEngineOptions {
            stream_fn: Some(make_stream_fn()),
            ..FxEngineOptions::default()
        },
    );
    host2
        .import_snapshot(snapshot)
        .await
        .expect("import snapshot");

    host2.ingest_record(json!({
        "id": "open-2",
        "type": "open_session",
        "durableSessionId": "durable-deny-1",
        "context": { "memory_write": "deny" }
    }));
    let mut handle2 = String::new();
    while let Some(ev) = out_rx2.recv().await {
        if ev["id"] == "open-2" {
            handle2 = ev["data"]["sessionId"].as_str().expect("h2").to_owned();
            break;
        }
    }
    host2.ingest_record(json!({
        "id": "p2",
        "type": "prompt",
        "sessionId": handle2,
        "message": "Second message after cold restart"
    }));
    while let Some(ev) = out_rx2.recv().await {
        if ev["type"] == "agent_settled" && ev["sessionId"] == handle2 {
            break;
        }
    }

    // Turn 1 sees [system, user]; Turn 2 on a fresh host sees [system, user, assistant, user].
    let recorded = seen_roles.lock().expect("roles").clone();
    assert_eq!(
        recorded,
        vec![
            vec!["system".to_owned(), "user".to_owned()],
            vec![
                "system".to_owned(),
                "user".to_owned(),
                "assistant".to_owned(),
                "user".to_owned(),
            ],
        ]
    );
}
