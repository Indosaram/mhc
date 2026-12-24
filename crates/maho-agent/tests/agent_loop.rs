use crate::support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use maho_agent::{
    AgentContext, AgentEvent, AgentLoopConfig, AgentMessage, AgentTool, AgentToolResult, StreamFn,
    ToolExecutionMode, agent_loop, agent_loop_continue, identity_convert_to_llm, run_agent_loop,
};
use maho_ai::types::{
    AssistantMessage, AssistantMessageEvent, ContentBlock, Message, StopReason, ThinkingContent,
    ToolResultMessage,
};
use maho_ai::utils::abort::AbortController;
use maho_ai::utils::event_stream::AssistantMessageEventStream;
use serde_json::json;
use support::{
    assistant, collect_events, event_names, message_stream, recording_tool, result_tool,
    scripted_stream_fn, test_model, text_block, tool_call, user_message,
};

fn thinking_block(message: &AgentMessage, index: usize) -> &ThinkingContent {
    let assistant = message.as_assistant().expect("assistant message");
    match &assistant.content[index] {
        ContentBlock::Thinking(block) => block,
        other => panic!("expected thinking block, got {}", other.type_name()),
    }
}

fn thinking_partial(thinking: &str) -> AssistantMessage {
    assistant(
        vec![ContentBlock::Thinking(ThinkingContent {
            thinking: thinking.to_owned(),
            ..Default::default()
        })],
        StopReason::Stop,
    )
}

fn event_stream(
    events: Vec<AssistantMessageEvent>,
    end: Option<AssistantMessage>,
) -> AssistantMessageEventStream {
    let stream = AssistantMessageEventStream::assistant();
    for event in events {
        stream.push(event);
    }
    if let Some(message) = end {
        stream.end(Some(message));
    }
    stream
}

fn stream_fn_of(events: Vec<AssistantMessageEvent>) -> StreamFn {
    Arc::new(move |_model, _context, _options| event_stream(events.clone(), None))
}

fn stream_fn_ending_with(events: Vec<AssistantMessageEvent>, end: AssistantMessage) -> StreamFn {
    Arc::new(move |_model, _context, _options| event_stream(events.clone(), Some(end.clone())))
}

async fn collect_with_timeout(
    stream: &maho_ai::utils::event_stream::EventStream<AgentEvent, Vec<AgentMessage>>,
) -> Vec<AgentEvent> {
    tokio::time::timeout(std::time::Duration::from_secs(5), collect_events(stream))
        .await
        .expect("agent loop stream did not terminate")
}

fn context_with(tools: Vec<AgentTool>) -> AgentContext {
    AgentContext {
        declared_tools: None,
        system_prompt: String::new(),
        system_prompt_stable_prefix: None,
        messages: Vec::new(),
        tools: Some(tools),
    }
}

#[tokio::test]
async fn uses_the_configured_default_when_a_legacy_caller_omits_stream_fn() {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    maho_agent::set_default_stream_fn(Some(Arc::new(move |_model, _context, _options| {
        counter.fetch_add(1, Ordering::SeqCst);
        message_stream(assistant(vec![text_block("fallback")], StopReason::Stop))
    })));

    let config = AgentLoopConfig::new(test_model(), identity_convert_to_llm());
    let stream = agent_loop(
        vec![user_message("Hello")],
        context_with(Vec::new()),
        config,
        None,
        None,
    );
    let _ = collect_with_timeout(&stream).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    maho_agent::set_default_stream_fn(None);
}

#[tokio::test]
async fn preserves_provider_partials_through_terminal_delivery() {
    for reason in [StopReason::Stop, StopReason::Error] {
        let partial = |blocks| assistant(blocks, StopReason::Stop);
        let start = AssistantMessageEvent::Start {
            partial: partial(Vec::new()),
        };
        let text = text_block("answer");
        let thought = thinking_partial("why").content.remove(0);
        let call = tool_call("call-1", "fixture", json!({"x": 1}));
        let blocks = vec![text.clone(), thought.clone(), call];
        let updates = vec![
            AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: "answer".into(),
                partial: partial(vec![text.clone()]),
            },
            AssistantMessageEvent::ThinkingStart {
                content_index: 1,
                partial: partial(vec![
                    text.clone(),
                    ContentBlock::Thinking(ThinkingContent::default()),
                ]),
            },
            AssistantMessageEvent::ThinkingDelta {
                content_index: 1,
                delta: "why".into(),
                partial: partial(vec![text, thought]),
            },
            AssistantMessageEvent::ToolcallDelta {
                content_index: 2,
                delta: "{\"x\":1}".into(),
                partial: partial(blocks),
            },
        ];
        // End with a separate text payload to distinguish the terminal from the last partial.
        let terminal = assistant(vec![text_block("final")], reason);
        let end = if reason == StopReason::Stop {
            AssistantMessageEvent::Done {
                reason: maho_ai::types::DoneReason::Stop,
                message: terminal.clone(),
            }
        } else {
            AssistantMessageEvent::Error {
                reason: maho_ai::types::ErrorReason::Error,
                error: terminal.clone(),
            }
        };
        let provider = std::iter::once(start)
            .chain(updates.iter().cloned())
            .chain(std::iter::once(end))
            .collect();
        let stream = agent_loop(
            vec![user_message("fixture")],
            context_with(Vec::new()),
            AgentLoopConfig::new(test_model(), identity_convert_to_llm()),
            None,
            Some(stream_fn_of(provider)),
        );
        let events = collect_with_timeout(&stream).await;
        let mut observed = events.iter().filter(|event| match event {
            AgentEvent::MessageUpdate { .. } => true,
            AgentEvent::MessageStart { message, .. } | AgentEvent::MessageEnd { message } => {
                message.as_assistant().is_some()
            }
            _ => false,
        });
        assert!(
            matches!(observed.next(), Some(AgentEvent::MessageStart { message, .. })
            if message.as_assistant().expect("assistant").content.is_empty())
        );
        let received: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::MessageUpdate {
                    assistant_message_event,
                    ..
                } => Some(assistant_message_event),
                _ => None,
            })
            .collect();
        let ended: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::MessageEnd { message } => message.as_assistant(),
                _ => None,
            })
            .collect();
        eprintln!(
            "RP2_OWNER {}",
            serde_json::json!({"tag": "partials", "argv": maho_support::args_lossy().collect::<Vec<_>>(), "exe": std::env::current_exe().expect("current test executable"), "data": {"provider": updates, "received": received, "terminal": ended}})
        );
        for expected in &updates {
            assert!(
                matches!(observed.next(), Some(AgentEvent::MessageUpdate { assistant_message_event, .. })
                if assistant_message_event == expected)
            );
        }
        assert!(
            matches!(observed.next(), Some(AgentEvent::MessageEnd { message })
            if message.as_assistant().is_some_and(|end| end.content == terminal.content && end.stop_reason == reason))
        );
        assert!(observed.next().is_none());
    }
}

#[tokio::test]
async fn stamps_thinking_timing_on_a_completed_thinking_block() {
    let stream = agent_loop(
        vec![user_message("Hello")],
        AgentContext {
            declared_tools: None,
            system_prompt: "Test".to_owned(),
            system_prompt_stable_prefix: None,
            messages: Vec::new(),
            tools: Some(Vec::new()),
        },
        AgentLoopConfig::new(test_model(), identity_convert_to_llm()),
        None,
        Some(stream_fn_of(vec![
            AssistantMessageEvent::Start {
                partial: assistant(Vec::new(), StopReason::Stop),
            },
            AssistantMessageEvent::ThinkingStart {
                content_index: 0,
                partial: thinking_partial(""),
            },
            AssistantMessageEvent::ThinkingDelta {
                content_index: 0,
                delta: "reasoning".to_owned(),
                partial: thinking_partial("reasoning"),
            },
            AssistantMessageEvent::ThinkingEnd {
                content_index: 0,
                content: "reasoning".to_owned(),
                partial: thinking_partial("reasoning"),
            },
            AssistantMessageEvent::Done {
                reason: maho_ai::types::DoneReason::Stop,
                message: thinking_partial("reasoning"),
            },
        ])),
    );
    let events = collect_with_timeout(&stream).await;
    let messages = stream.result().await.expect("result");
    let block = thinking_block(&messages[1], 0);
    let started_at = block.started_at.expect("startedAt");
    let ended_at = block.ended_at.expect("endedAt");
    assert!(ended_at >= started_at);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AgentEvent::MessageUpdate { .. }))
    );
}

#[tokio::test]
async fn stamps_independent_timing_for_two_thinking_blocks() {
    let two = |first: &str, second: &str| {
        assistant(
            vec![
                ContentBlock::Thinking(ThinkingContent {
                    thinking: first.to_owned(),
                    ..Default::default()
                }),
                ContentBlock::Thinking(ThinkingContent {
                    thinking: second.to_owned(),
                    ..Default::default()
                }),
            ],
            StopReason::Stop,
        )
    };
    let stream = agent_loop(
        vec![user_message("Hello")],
        context_with(Vec::new()),
        AgentLoopConfig::new(test_model(), identity_convert_to_llm()),
        None,
        Some(stream_fn_of(vec![
            AssistantMessageEvent::Start {
                partial: assistant(Vec::new(), StopReason::Stop),
            },
            AssistantMessageEvent::ThinkingStart {
                content_index: 0,
                partial: two("", ""),
            },
            AssistantMessageEvent::ThinkingEnd {
                content_index: 0,
                content: "one".to_owned(),
                partial: two("one", ""),
            },
            AssistantMessageEvent::ThinkingStart {
                content_index: 1,
                partial: two("one", ""),
            },
            AssistantMessageEvent::ThinkingEnd {
                content_index: 1,
                content: "two".to_owned(),
                partial: two("one", "two"),
            },
            AssistantMessageEvent::Done {
                reason: maho_ai::types::DoneReason::Stop,
                message: two("one", "two"),
            },
        ])),
    );
    let _ = collect_with_timeout(&stream).await;
    let messages = stream.result().await.expect("result");
    for index in [0, 1] {
        let block = thinking_block(&messages[1], index);
        let started_at = block.started_at.expect("startedAt");
        let ended_at = block.ended_at.expect("endedAt");
        assert!(ended_at >= started_at);
    }
}

#[tokio::test]
async fn keeps_started_at_stable_across_thinking_updates() {
    let stream = agent_loop(
        vec![user_message("Hello")],
        context_with(Vec::new()),
        AgentLoopConfig::new(test_model(), identity_convert_to_llm()),
        None,
        Some(stream_fn_of(vec![
            AssistantMessageEvent::Start {
                partial: assistant(Vec::new(), StopReason::Stop),
            },
            AssistantMessageEvent::ThinkingStart {
                content_index: 0,
                partial: thinking_partial(""),
            },
            AssistantMessageEvent::ThinkingDelta {
                content_index: 0,
                delta: "reasoning".to_owned(),
                partial: thinking_partial("reasoning"),
            },
            AssistantMessageEvent::ThinkingEnd {
                content_index: 0,
                content: "reasoning".to_owned(),
                partial: thinking_partial("reasoning"),
            },
            AssistantMessageEvent::Done {
                reason: maho_ai::types::DoneReason::Stop,
                message: thinking_partial("reasoning"),
            },
        ])),
    );
    let events = collect_with_timeout(&stream).await;
    let started_ats: Vec<i64> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::MessageUpdate {
                message,
                assistant_message_event: AssistantMessageEvent::ThinkingStart { .. },
            }
            | AgentEvent::MessageUpdate {
                message,
                assistant_message_event: AssistantMessageEvent::ThinkingDelta { .. },
            }
            | AgentEvent::MessageUpdate {
                message,
                assistant_message_event: AssistantMessageEvent::ThinkingEnd { .. },
            } => thinking_block(message, 0).started_at,
            _ => None,
        })
        .collect();
    assert_eq!(started_ats.len(), 3);
    assert!(
        started_ats
            .iter()
            .all(|started_at| *started_at == started_ats[0])
    );
}

#[tokio::test]
async fn closes_thinking_timing_on_abort_error_events() {
    let stream = agent_loop(
        vec![user_message("Hello")],
        context_with(Vec::new()),
        AgentLoopConfig::new(test_model(), identity_convert_to_llm()),
        None,
        Some(stream_fn_of(vec![
            AssistantMessageEvent::Start {
                partial: assistant(Vec::new(), StopReason::Stop),
            },
            AssistantMessageEvent::ThinkingStart {
                content_index: 0,
                partial: thinking_partial(""),
            },
            AssistantMessageEvent::Error {
                reason: maho_ai::types::ErrorReason::Aborted,
                error: assistant(
                    vec![ContentBlock::Thinking(ThinkingContent::default())],
                    StopReason::Aborted,
                ),
            },
        ])),
    );
    let _ = collect_with_timeout(&stream).await;
    let messages = stream.result().await.expect("result");
    let block = thinking_block(&messages[1], 0);
    assert!(block.ended_at.expect("endedAt") >= block.started_at.expect("startedAt"));
}

#[tokio::test]
async fn closes_unterminated_thinking_timing_when_the_stream_falls_through() {
    let stream = agent_loop(
        vec![user_message("Hello")],
        context_with(Vec::new()),
        AgentLoopConfig::new(test_model(), identity_convert_to_llm()),
        None,
        Some(stream_fn_ending_with(
            vec![
                AssistantMessageEvent::Start {
                    partial: assistant(Vec::new(), StopReason::Stop),
                },
                AssistantMessageEvent::ThinkingStart {
                    content_index: 0,
                    partial: thinking_partial(""),
                },
            ],
            thinking_partial(""),
        )),
    );
    let _ = collect_with_timeout(&stream).await;
    let messages = stream.result().await.expect("result");
    let block = thinking_block(&messages[1], 0);
    assert!(block.ended_at.expect("endedAt") >= block.started_at.expect("startedAt"));
}

#[tokio::test]
async fn leaves_messages_without_thinking_events_unaffected() {
    let final_message = assistant(vec![text_block("answer")], StopReason::Stop);
    let stream = agent_loop(
        vec![user_message("Hello")],
        context_with(Vec::new()),
        AgentLoopConfig::new(test_model(), identity_convert_to_llm()),
        None,
        Some(stream_fn_of(vec![AssistantMessageEvent::Done {
            reason: maho_ai::types::DoneReason::Stop,
            message: final_message.clone(),
        }])),
    );
    let _ = collect_with_timeout(&stream).await;
    let messages = stream.result().await.expect("result");
    let mut expected = final_message;
    expected.thinking_level = Some(maho_ai::types::ModelThinkingLevel::Off);
    let actual = messages[1].as_assistant().expect("assistant");
    let timing = actual.timing.clone().expect("response timing is stamped");
    assert!(timing.ended_at >= timing.requested_at);
    expected.timing = Some(timing);
    assert_eq!(actual, &expected);
    assert_eq!(
        messages[1].as_assistant().expect("assistant").content.len(),
        1
    );
}

#[tokio::test]
async fn emits_events_with_agent_message_types() {
    let stream = agent_loop(
        vec![user_message("Hello")],
        context_with(Vec::new()),
        AgentLoopConfig::new(test_model(), identity_convert_to_llm()),
        None,
        Some(scripted_stream_fn(vec![assistant(
            vec![text_block("Hi there")],
            StopReason::Stop,
        )])),
    );
    let events = collect_with_timeout(&stream).await;
    assert_eq!(events.first().map(support::event_name), Some("agent_start"));
    assert_eq!(events.last().map(support::event_name), Some("agent_end"));
    let names = event_names(&events);
    assert!(names.contains(&"message_start"));
    assert!(names.contains(&"message_end"));
    assert!(names.contains(&"turn_start"));
    assert!(names.contains(&"turn_end"));
}

#[tokio::test]
async fn emits_a_terminal_assistant_error_when_stream_creation_throws() {
    let throwing: StreamFn = Arc::new(|_model, _context, _options| {
        let stream = AssistantMessageEventStream::assistant();
        stream.fail(maho_ai::utils::event_stream::StreamError::new("boom"));
        stream
    });
    let stream = agent_loop(
        vec![user_message("Hello")],
        context_with(Vec::new()),
        AgentLoopConfig::new(test_model(), identity_convert_to_llm()),
        None,
        Some(throwing),
    );
    let _ = collect_with_timeout(&stream).await;
    let messages = stream.result().await.expect("result");
    let last = messages
        .last()
        .and_then(AgentMessage::as_assistant)
        .expect("assistant message");
    assert_eq!(last.stop_reason, StopReason::Error);
}

#[tokio::test]
async fn fails_the_turn_when_provider_stream_stays_idle_past_timeout_ms() {
    let mut config = AgentLoopConfig::new(test_model(), identity_convert_to_llm());
    config.options.stream.request.timeout_ms = Some(20);
    let idle: StreamFn = Arc::new(|_model, _context, _options| {
        let stream = AssistantMessageEventStream::assistant();
        stream.push(AssistantMessageEvent::Start {
            partial: assistant(Vec::new(), StopReason::Pending),
        });
        stream
    });
    let stream = agent_loop(
        vec![user_message("Hello")],
        context_with(Vec::new()),
        config,
        None,
        Some(idle),
    );
    let _ = collect_with_timeout(&stream).await;
    let messages = stream.result().await.expect("result");
    let last = messages
        .last()
        .and_then(AgentMessage::as_assistant)
        .expect("assistant message");
    assert_eq!(last.stop_reason, StopReason::Error);
    assert!(
        last.error_message
            .as_deref()
            .unwrap_or_default()
            .contains("Idle timeout")
    );
}

#[tokio::test]
async fn aborts_the_provider_request_signal_when_the_caller_aborts_mid_stream() {
    let controller = AbortController::new();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let started_tx = std::sync::Mutex::new(Some(started_tx));
    let seen_signal: Arc<std::sync::Mutex<Option<maho_ai::utils::abort::AbortSignal>>> =
        Arc::new(std::sync::Mutex::new(None));
    let sink = Arc::clone(&seen_signal);
    let hanging: StreamFn = Arc::new(move |_model, _context, options| {
        *sink.lock().unwrap() = options.and_then(|options| options.simple.stream.request.signal);
        if let Some(sender) = started_tx.lock().unwrap().take() {
            let _ = sender.send(());
        }
        let stream = AssistantMessageEventStream::assistant();
        stream.push(AssistantMessageEvent::Start {
            partial: assistant(Vec::new(), StopReason::Pending),
        });
        stream
    });
    let stream = agent_loop(
        vec![user_message("Hello")],
        context_with(Vec::new()),
        AgentLoopConfig::new(test_model(), identity_convert_to_llm()),
        Some(controller.signal()),
        Some(hanging),
    );
    let collector = stream.clone();
    let task = tokio::spawn(async move { collect_events(&collector).await });
    started_rx.await.expect("stream function called");
    controller.abort(None);
    let events = tokio::time::timeout(std::time::Duration::from_secs(5), task)
        .await
        .expect("terminates")
        .expect("join");
    assert_eq!(events.last().map(support::event_name), Some("agent_end"));
    let signal = seen_signal.lock().unwrap().clone().expect("request signal");
    assert!(signal.aborted());
}

#[tokio::test]
async fn attaches_fallback_error_details_when_a_terminal_error_event_omits_them() {
    let stream = agent_loop(
        vec![user_message("Hello")],
        context_with(Vec::new()),
        AgentLoopConfig::new(test_model(), identity_convert_to_llm()),
        None,
        Some(stream_fn_of(vec![
            AssistantMessageEvent::Start {
                partial: assistant(Vec::new(), StopReason::Pending),
            },
            AssistantMessageEvent::Error {
                reason: maho_ai::types::ErrorReason::Error,
                error: assistant(Vec::new(), StopReason::Error),
            },
        ])),
    );
    let _ = collect_with_timeout(&stream).await;
    let messages = stream.result().await.expect("result");
    let last = messages
        .last()
        .and_then(AgentMessage::as_assistant)
        .expect("assistant message");
    assert_eq!(last.stop_reason, StopReason::Error);
    assert_eq!(last.error_message.as_deref(), Some("Error"));
}

#[tokio::test]
async fn applies_transform_context_before_convert_to_llm() {
    let order = Arc::new(std::sync::Mutex::new(Vec::new()));
    let transform_order = Arc::clone(&order);
    let convert_order = Arc::clone(&order);
    let mut config = AgentLoopConfig::new(
        test_model(),
        Arc::new(move |messages: Vec<AgentMessage>| {
            convert_order.lock().unwrap().push("convert".to_owned());
            Box::pin(async move { messages.into_iter().map(AgentMessage::into_llm).collect() })
        }),
    );
    config.transform_context = Some(Arc::new(move |messages: Vec<AgentMessage>, _signal| {
        transform_order.lock().unwrap().push("transform".to_owned());
        Box::pin(async move { messages })
    }));
    let stream = agent_loop(
        vec![user_message("Hello")],
        context_with(Vec::new()),
        config,
        None,
        Some(scripted_stream_fn(vec![assistant(
            vec![text_block("Hi")],
            StopReason::Stop,
        )])),
    );
    let _ = collect_with_timeout(&stream).await;
    assert_eq!(
        *order.lock().unwrap(),
        vec!["transform".to_owned(), "convert".to_owned()]
    );
}

#[tokio::test]
async fn handles_tool_calls_and_results() {
    let (tool, seen) = recording_tool("weather");
    let stream = agent_loop(
        vec![user_message("Weather?")],
        context_with(vec![tool]),
        AgentLoopConfig::new(test_model(), identity_convert_to_llm()),
        None,
        Some(scripted_stream_fn(vec![
            assistant(
                vec![tool_call("call-1", "weather", json!({ "city": "Seoul" }))],
                StopReason::ToolUse,
            ),
            assistant(vec![text_block("done")], StopReason::Stop),
        ])),
    );
    let events = collect_with_timeout(&stream).await;
    let messages = stream.result().await.expect("result");
    assert_eq!(*seen.lock().unwrap(), vec![json!({ "city": "Seoul" })]);
    let tool_results: Vec<&ToolResultMessage> = messages
        .iter()
        .filter_map(|message| match message {
            AgentMessage::Llm(Message::ToolResult(result)) => Some(result),
            _ => None,
        })
        .collect();
    assert_eq!(tool_results.len(), 1);
    assert_eq!(tool_results[0].tool_name, "weather");
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AgentEvent::ToolExecutionStart { .. }))
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AgentEvent::ToolExecutionEnd { .. }))
            .count(),
        1
    );
}

#[tokio::test]
async fn does_not_execute_tool_calls_from_a_length_truncated_assistant_message() {
    let (tool, seen) = recording_tool("weather");
    let stream = agent_loop(
        vec![user_message("Weather?")],
        context_with(vec![tool]),
        AgentLoopConfig::new(test_model(), identity_convert_to_llm()),
        None,
        Some(scripted_stream_fn(vec![
            assistant(
                vec![tool_call("call-1", "weather", json!({ "city": "Seoul" }))],
                StopReason::Length,
            ),
            assistant(vec![text_block("done")], StopReason::Stop),
        ])),
    );
    let _ = collect_with_timeout(&stream).await;
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn returns_a_registered_removed_tool_hint_before_extension_hooks() {
    let before_calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&before_calls);
    let mut config = AgentLoopConfig::new(test_model(), identity_convert_to_llm());
    config.removed_tool_hints = Some(
        [(
            "exec".to_owned(),
            "exec was removed; use eval({ language: \"js\", code }) instead.".to_owned(),
        )]
        .into_iter()
        .collect(),
    );
    config.before_tool_call = Some(Arc::new(move |_context, _signal| {
        counter.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { None })
    }));
    let stream = agent_loop(
        vec![user_message("run code")],
        context_with(Vec::new()),
        config,
        None,
        Some(scripted_stream_fn(vec![
            assistant(
                vec![tool_call("removed-exec", "exec", json!({}))],
                StopReason::ToolUse,
            ),
            assistant(vec![text_block("done")], StopReason::Stop),
        ])),
    );
    let _ = collect_with_timeout(&stream).await;
    let messages = stream.result().await.expect("result");
    let result = messages
        .iter()
        .find_map(|message| match message {
            AgentMessage::Llm(Message::ToolResult(result)) => Some(result),
            _ => None,
        })
        .expect("tool result");
    assert!(result.is_error);
    assert_eq!(
        result.content,
        vec![text_block(
            "Tool exec not found. exec was removed; use eval({ language: \"js\", code }) instead."
        )]
    );
    assert_eq!(before_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn emits_tool_execution_end_in_completion_order_but_persists_tool_results_in_source_order() {
    let first = result_tool("first", AgentToolResult::text("first done"));
    let second = result_tool("second", AgentToolResult::text("second done"));
    let stream = agent_loop(
        vec![user_message("go")],
        context_with(vec![first, second]),
        AgentLoopConfig::new(test_model(), identity_convert_to_llm()),
        None,
        Some(scripted_stream_fn(vec![
            assistant(
                vec![
                    tool_call("call-1", "first", json!({})),
                    tool_call("call-2", "second", json!({})),
                ],
                StopReason::ToolUse,
            ),
            assistant(vec![text_block("done")], StopReason::Stop),
        ])),
    );
    let _ = collect_with_timeout(&stream).await;
    let messages = stream.result().await.expect("result");
    let persisted: Vec<String> = messages
        .iter()
        .filter_map(|message| match message {
            AgentMessage::Llm(Message::ToolResult(result)) => Some(result.tool_name.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(persisted, vec!["first".to_owned(), "second".to_owned()]);
}

#[tokio::test]
async fn keeps_sequential_tool_calls_mutually_exclusive_with_default_parallel_config() {
    let mut sequential = result_tool("sequential_tool", AgentToolResult::text("ok"));
    sequential.execution_mode = Some(ToolExecutionMode::Sequential);
    let concurrent = result_tool("parallel_tool", AgentToolResult::text("ok"));
    let stream = agent_loop(
        vec![user_message("go")],
        context_with(vec![sequential, concurrent]),
        AgentLoopConfig::new(test_model(), identity_convert_to_llm()),
        None,
        Some(scripted_stream_fn(vec![
            assistant(
                vec![
                    tool_call("call-1", "sequential_tool", json!({})),
                    tool_call("call-2", "parallel_tool", json!({})),
                ],
                StopReason::ToolUse,
            ),
            assistant(vec![text_block("done")], StopReason::Stop),
        ])),
    );
    let _ = collect_with_timeout(&stream).await;
    let messages = stream.result().await.expect("result");
    let persisted: Vec<String> = messages
        .iter()
        .filter_map(|message| match message {
            AgentMessage::Llm(Message::ToolResult(result)) => Some(result.tool_name.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        persisted,
        vec!["sequential_tool".to_owned(), "parallel_tool".to_owned()]
    );
}

#[tokio::test]
async fn uses_prepare_next_turn_snapshot_before_continuing() {
    let mut config = AgentLoopConfig::new(test_model(), identity_convert_to_llm());
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    config.prepare_next_turn = Some(Arc::new(move |_context| {
        counter.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { None })
    }));
    let stream = agent_loop(
        vec![user_message("go")],
        context_with(Vec::new()),
        config,
        None,
        Some(scripted_stream_fn(vec![assistant(
            vec![text_block("hi")],
            StopReason::Stop,
        )])),
    );
    let _ = collect_with_timeout(&stream).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn stops_after_the_current_turn_when_should_stop_after_turn_returns_true() {
    let mut config = AgentLoopConfig::new(test_model(), identity_convert_to_llm());
    config.should_stop_after_turn = Some(Arc::new(|_context| Box::pin(async { true })));
    let stream_fn = scripted_stream_fn(vec![assistant(vec![text_block("hi")], StopReason::Stop)]);
    let recording = Arc::clone(&stream_fn);
    let stream = agent_loop(
        vec![user_message("go")],
        context_with(Vec::new()),
        config,
        None,
        Some(Arc::new(move |model, context, options| {
            recording(model, context, options)
        })),
    );
    let _ = collect_with_timeout(&stream).await;
    let messages = stream.result().await.expect("result");
    assert_eq!(messages.len(), 2);
}

#[tokio::test]
async fn stops_after_a_tool_batch_when_every_tool_result_sets_terminate_true() {
    let mut terminating = AgentToolResult::text("stopping");
    terminating.terminate = Some(true);
    let tool = result_tool("terminating_tool", terminating);
    let stream = agent_loop(
        vec![user_message("go")],
        context_with(vec![tool]),
        AgentLoopConfig::new(test_model(), identity_convert_to_llm()),
        None,
        Some(scripted_stream_fn(vec![
            assistant(
                vec![tool_call("call-1", "terminating_tool", json!({}))],
                StopReason::ToolUse,
            ),
            assistant(vec![text_block("should not run")], StopReason::Stop),
        ])),
    );
    let _ = collect_with_timeout(&stream).await;
    let messages = stream.result().await.expect("result");
    assert!(messages.iter().all(|message| {
        message
            .as_assistant()
            .map(|assistant| {
                assistant.content.iter().all(|block| {
            !matches!(block, ContentBlock::Text(text) if text.text == "should not run")
        })
            })
            .unwrap_or(true)
    }));
}

#[tokio::test]
async fn throws_when_context_has_no_messages() {
    let context = AgentContext {
        declared_tools: None,
        system_prompt: String::new(),
        system_prompt_stable_prefix: None,
        messages: Vec::new(),
        tools: Some(Vec::new()),
    };
    let config = AgentLoopConfig::new(test_model(), identity_convert_to_llm());
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = agent_loop_continue(context, config, None, Some(scripted_stream_fn(Vec::new())));
    }));
    assert!(result.is_err());
}

#[tokio::test]
async fn continues_from_existing_context_without_emitting_user_message_events() {
    let mut context = context_with(Vec::new());
    context.messages.push(user_message("earlier"));
    let stream = agent_loop_continue(
        context,
        AgentLoopConfig::new(test_model(), identity_convert_to_llm()),
        None,
        Some(scripted_stream_fn(vec![assistant(
            vec![text_block("hi")],
            StopReason::Stop,
        )])),
    );
    let events = collect_with_timeout(&stream).await;
    assert_eq!(events.first().map(support::event_name), Some("agent_start"));
    assert_eq!(events.last().map(support::event_name), Some("agent_end"));
}

#[tokio::test]
async fn two_sequential_tool_calls_produce_the_senpi_event_sequence() {
    let first = result_tool("weather", AgentToolResult::text("weather:Seoul"));
    let second = result_tool("forecast", AgentToolResult::text("forecast:Seoul"));
    let stream = agent_loop(
        vec![user_message("Weather?")],
        context_with(vec![first, second]),
        AgentLoopConfig::new(test_model(), identity_convert_to_llm()),
        None,
        Some(scripted_stream_fn(vec![
            assistant(
                vec![tool_call("call-1", "weather", json!({ "city": "Seoul" }))],
                StopReason::ToolUse,
            ),
            assistant(
                vec![tool_call("call-2", "forecast", json!({ "city": "Seoul" }))],
                StopReason::ToolUse,
            ),
            assistant(vec![text_block("done")], StopReason::Stop),
        ])),
    );
    let events = collect_with_timeout(&stream).await;

    assert_eq!(
        event_names(&events),
        vec![
            "agent_start",
            "turn_start",
            "message_start",
            "message_end",
            "message_start",
            "message_end",
            "tool_execution_start",
            "tool_execution_end",
            "message_start",
            "message_end",
            "turn_end",
            "turn_start",
            "message_start",
            "message_end",
            "tool_execution_start",
            "tool_execution_end",
            "message_start",
            "message_end",
            "turn_end",
            "turn_start",
            "message_start",
            "message_end",
            "turn_end",
            "agent_end",
        ]
    );
}

#[tokio::test]
async fn stops_before_polling_steering_when_a_tool_aborts_the_run() {
    let controller = AbortController::new();
    let signal = controller.signal();
    let execute: support::ToolExecuteFn = Arc::new(move |_id, _args, tool_signal, _on_update| {
        let tool_signal = tool_signal.unwrap_or_else(|| signal.clone());
        Box::pin(async move {
            tool_signal.cancelled().await;
            AgentToolResult {
                is_error: Some(true),
                ..AgentToolResult::text("Operation aborted")
            }
        })
    });
    let wait_tool = AgentTool {
        label: "Wait".to_owned(),
        prepare_arguments: None,
        execute,
        replay: None,
        execution_mode: None,
        tool: maho_ai::types::Tool {
            name: "wait".to_owned(),
            description: "Wait for abort".to_owned(),
            parameters: json!({ "type": "object", "properties": { "value": { "type": "string" } } }),
            output_schema: None,
            freeform: None,
            constrained_sampling: None,
        },
    };

    let steering_polls = Arc::new(AtomicUsize::new(0));
    let polls = Arc::clone(&steering_polls);
    let delivered = Arc::new(std::sync::Mutex::new(false));
    let delivered_sink = Arc::clone(&delivered);
    let steering_signal = controller.signal();
    let mut config = AgentLoopConfig::new(test_model(), identity_convert_to_llm());
    config.get_steering_messages = Some(Arc::new(move || {
        polls.fetch_add(1, Ordering::SeqCst);
        let mut delivered = delivered_sink
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !steering_signal.aborted() || *delivered {
            return Box::pin(async { Vec::new() });
        }
        *delivered = true;
        Box::pin(async { vec![user_message("queued after abort")] })
    }));

    let stream = agent_loop(
        vec![user_message("start")],
        context_with(vec![wait_tool]),
        config,
        Some(controller.signal()),
        Some(scripted_stream_fn(vec![
            assistant(
                vec![tool_call("tool-1", "wait", json!({ "value": "abort" }))],
                StopReason::ToolUse,
            ),
            assistant(vec![text_block("processed queued")], StopReason::Stop),
        ])),
    );

    let mut events = Vec::new();
    while let Some(event) = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
        .await
        .expect("terminates")
        .expect("stream ok")
    {
        if matches!(event, AgentEvent::ToolExecutionStart { .. }) {
            controller.abort(None);
        }
        events.push(event);
    }
    let messages = stream.result().await.expect("result");

    let user_texts: Vec<String> = messages
        .iter()
        .filter_map(|message| match message {
            AgentMessage::Llm(Message::User(user)) => match &user.content {
                maho_ai::types::UserContent::Text(text) => Some(text.clone()),
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert_eq!(user_texts, vec!["start".to_owned()]);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AgentEvent::TurnStart))
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AgentEvent::AgentEnd { .. }))
            .count(),
        1
    );
    assert_eq!(steering_polls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn the_recording_sink_receives_the_same_sequence_as_the_stream() {
    let (emit, recorded) = support::recording_sink();
    let stream_fn: StreamFn =
        scripted_stream_fn(vec![assistant(vec![text_block("hi")], StopReason::Stop)]);
    run_agent_loop(
        vec![user_message("Hello")],
        context_with(Vec::new()),
        AgentLoopConfig::new(test_model(), identity_convert_to_llm()),
        emit,
        None,
        Some(stream_fn),
    )
    .await
    .expect("run_agent_loop succeeds");
    let events = recorded.lock().unwrap().clone();
    assert_eq!(events.first().map(support::event_name), Some("agent_start"));
    assert_eq!(events.last().map(support::event_name), Some("agent_end"));
}

// senpi#3029: consumers key persisted entries by the message_end object, so a normalized copy loses
// its entry. Ported from agent-loop.test.ts "emits $label on message_end already normalized and
// hands that object to finishTurn and turn_end".
async fn settled_stop_reason_case(response: AssistantMessage, normalized: StopReason) {
    let (tool, _) = recording_tool("echo");
    let finished: Arc<std::sync::Mutex<Vec<AssistantMessage>>> = Arc::default();
    let finished_sink = finished.clone();
    let mut config = AgentLoopConfig::new(test_model(), identity_convert_to_llm());
    config.finish_turn = Some(Arc::new(move |context, _| {
        finished_sink
            .lock()
            .expect("finished")
            .push(context.message);
        Box::pin(async { None })
    }));
    let (emit, recorded) = support::recording_sink();
    run_agent_loop(
        vec![user_message("run")],
        context_with(vec![tool]),
        config,
        emit,
        None,
        Some(scripted_stream_fn(vec![
            response,
            assistant(vec![text_block("end")], StopReason::Stop),
        ])),
    )
    .await
    .expect("run_agent_loop succeeds");
    let events = recorded.lock().expect("events").clone();
    let ended: Vec<AssistantMessage> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::MessageEnd { message } => message.as_assistant().cloned(),
            _ => None,
        })
        .collect();
    let turn_ended: Vec<AssistantMessage> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::TurnEnd { message, .. } => message.as_assistant().cloned(),
            _ => None,
        })
        .collect();
    assert_eq!(ended[0].stop_reason, normalized);
    assert_eq!(finished.lock().expect("finished")[0], ended[0]);
    assert_eq!(turn_ended[0], ended[0]);
}

#[tokio::test]
async fn emits_a_stop_response_with_a_pending_tool_call_already_normalized_on_message_end() {
    settled_stop_reason_case(
        assistant(
            vec![tool_call("tool-1", "echo", json!({}))],
            StopReason::Stop,
        ),
        StopReason::ToolUse,
    )
    .await;
}

#[tokio::test]
async fn emits_a_tool_use_response_without_a_tool_call_already_normalized_on_message_end() {
    settled_stop_reason_case(
        assistant(vec![text_block("done")], StopReason::ToolUse),
        StopReason::Stop,
    )
    .await;
}

// senpi 034eda3565: only the provider stream `start` marks `message_start` as streaming.
#[tokio::test]
async fn marks_only_the_provider_stream_start_as_streaming() {
    let partial = assistant(vec![], StopReason::Stop);
    let done = assistant(vec![text_block("hi")], StopReason::Stop);
    let events = collect_with_timeout(&agent_loop(
        vec![user_message("Hello")],
        context_with(Vec::new()),
        AgentLoopConfig::new(test_model(), identity_convert_to_llm()),
        None,
        Some(stream_fn_of(vec![
            AssistantMessageEvent::Start { partial },
            AssistantMessageEvent::Done {
                reason: maho_ai::types::DoneReason::Stop,
                message: done,
            },
        ])),
    ))
    .await;
    let starts: Vec<(&str, Option<bool>)> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::MessageStart { message, streaming } => Some((message.role(), *streaming)),
            _ => None,
        })
        .collect();
    assert_eq!(starts, vec![("user", None), ("assistant", Some(true))]);
}

#[tokio::test]
async fn runs_every_parallel_call_with_its_declared_array_argument_6265() {
    let received: Arc<std::sync::Mutex<std::collections::BTreeMap<String, serde_json::Value>>> =
        Arc::default();
    let received_sink = received.clone();
    let tool = AgentTool {
        label: "Generate image".into(),
        prepare_arguments: None,
        replay: None,
        execution_mode: None,
        tool: maho_ai::types::Tool {
            name: "generate_image".into(),
            description: "Image tool".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "prompt": { "type": "string" },
                    "reference_image_paths": {
                        "type": "array",
                        "items": { "type": "string", "minLength": 1 },
                        "minItems": 1,
                        "maxItems": 5
                    }
                },
                "required": ["prompt"]
            }),
            output_schema: None,
            freeform: None,
            constrained_sampling: None,
        },
        execute: Arc::new(move |id, params, _, _| {
            let received_sink = received_sink.clone();
            Box::pin(async move {
                received_sink
                    .lock()
                    .expect("received")
                    .insert(id, params["reference_image_paths"].clone());
                AgentToolResult::text("ok")
            })
        }),
    };

    let intended = [
        vec!["/refs/a.png", "/refs/b.png"],
        vec!["/refs/c.png"],
        vec!["/refs/d.png", "/refs/e.png"],
        vec!["/refs/f.png"],
    ];
    let tool_calls: Vec<ContentBlock> = intended
        .iter()
        .enumerate()
        .map(|(index, paths)| {
            let arg_value = if index == 0 {
                json!(paths)
            } else {
                serde_json::Value::String(
                    serde_json::to_string(paths).expect("serialize paths array"),
                )
            };
            tool_call(
                &format!("tool-{}", index + 1),
                "generate_image",
                json!({
                    "prompt": format!("image {}", index + 1),
                    "reference_image_paths": arg_value,
                }),
            )
        })
        .collect();

    let mut config = AgentLoopConfig::new(test_model(), identity_convert_to_llm());
    config.tool_execution = Some(ToolExecutionMode::Parallel);
    let stream = agent_loop(
        vec![user_message("four images")],
        context_with(vec![tool]),
        config,
        None,
        Some(scripted_stream_fn(vec![
            assistant(tool_calls, StopReason::ToolUse),
            assistant(vec![text_block("done")], StopReason::Stop),
        ])),
    );
    let events = collect_with_timeout(&stream).await;
    let failed: Vec<String> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                is_error: true,
                ..
            } => Some(tool_call_id.clone()),
            _ => None,
        })
        .collect();
    assert!(failed.is_empty());
    let actual: Vec<serde_json::Value> = {
        let guard = received.lock().expect("received");
        (1..=4)
            .filter_map(|i| guard.get(&format!("tool-{i}")).cloned())
            .collect()
    };
    let expected: Vec<serde_json::Value> = intended.iter().map(|p| json!(p)).collect();
    assert_eq!(actual, expected);
}

async fn run_interleave(
    tool_execution: Option<ToolExecutionMode>,
    open_gate_on: std::collections::BTreeMap<&'static str, &'static str>,
) -> Vec<String> {
    let trace: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
    let gates: Arc<std::collections::BTreeMap<&'static str, Arc<tokio::sync::Notify>>> = Arc::new(
        open_gate_on
            .values()
            .map(|id| (*id, Arc::new(tokio::sync::Notify::new())))
            .collect(),
    );

    let make_tool = |name: &str, mode: Option<ToolExecutionMode>| {
        let trace = trace.clone();
        let gates = gates.clone();
        AgentTool {
            label: name.to_owned(),
            prepare_arguments: None,
            replay: None,
            execution_mode: mode,
            tool: maho_ai::types::Tool {
                name: name.to_owned(),
                description: name.to_owned(),
                parameters: json!({ "type": "object" }),
                output_schema: None,
                freeform: None,
                constrained_sampling: None,
            },
            execute: Arc::new(move |tool_call_id, _, _, _| {
                let trace = trace.clone();
                let gates = gates.clone();
                Box::pin(async move {
                    trace
                        .lock()
                        .expect("trace")
                        .push(format!("run:{tool_call_id}"));
                    if let Some(gate) = gates.get(tool_call_id.as_str()) {
                        tokio::time::timeout(std::time::Duration::from_secs(2), gate.notified())
                            .await
                            .expect("gate opened");
                    }
                    trace
                        .lock()
                        .expect("trace")
                        .push(format!("done:{tool_call_id}"));
                    AgentToolResult::text(tool_call_id)
                })
            }),
        }
    };

    let batch = vec![
        tool_call("a", "par", json!({})),
        tool_call("b", "par", json!({})),
        tool_call("s", "seq", json!({})),
        tool_call("c", "par", json!({})),
        tool_call("d", "par", json!({})),
    ];
    let mut config = AgentLoopConfig::new(test_model(), identity_convert_to_llm());
    config.tool_execution = tool_execution;
    let trace_sink = trace.clone();
    let gates_sink = gates.clone();
    let open_map: std::collections::BTreeMap<String, String> = open_gate_on
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    let emit: maho_agent::AgentEventSink = Arc::new(move |event| {
        let trace_sink = trace_sink.clone();
        let gates_sink = gates_sink.clone();
        let open_map = open_map.clone();
        Box::pin(async move {
            let label = match &event {
                AgentEvent::ToolExecutionStart { tool_call_id, .. } => {
                    Some(format!("start:{tool_call_id}"))
                }
                AgentEvent::ToolExecutionEnd { tool_call_id, .. } => {
                    Some(format!("end:{tool_call_id}"))
                }
                AgentEvent::MessageEnd { message } => message
                    .as_tool_result()
                    .map(|tr| format!("result:{}", tr.tool_call_id)),
                _ => None,
            };
            if let Some(label) = label {
                trace_sink.lock().expect("trace").push(label.clone());
                if let Some(opens) = open_map.get(&label)
                    && let Some(gate) = gates_sink.get(opens.as_str())
                {
                    gate.notify_one();
                }
            }
        })
    });
    run_agent_loop(
        vec![user_message("run the batch")],
        context_with(vec![
            make_tool("par", None),
            make_tool("seq", Some(ToolExecutionMode::Sequential)),
        ]),
        config,
        emit,
        None,
        Some(scripted_stream_fn(vec![
            assistant(batch, StopReason::ToolUse),
            assistant(vec![text_block("done")], StopReason::Stop),
        ])),
    )
    .await
    .expect("interleave batch succeeds");
    trace.lock().expect("trace").clone()
}

#[tokio::test]
async fn tool_execution_sequential_finishes_each_call_result_included_before_next_starts() {
    let trace = run_interleave(
        Some(ToolExecutionMode::Sequential),
        std::collections::BTreeMap::new(),
    )
    .await;
    let expected: Vec<String> = ["a", "b", "s", "c", "d"]
        .into_iter()
        .flat_map(|id| {
            [
                format!("start:{id}"),
                format!("run:{id}"),
                format!("done:{id}"),
                format!("end:{id}"),
                format!("result:{id}"),
            ]
        })
        .collect();
    assert_eq!(trace, expected);
}

#[tokio::test]
async fn default_parallel_config_runs_waves_around_sequential_call_and_emits_results_in_order() {
    let trace = run_interleave(
        None,
        std::collections::BTreeMap::from([("end:b", "a"), ("end:d", "c")]),
    )
    .await;
    assert_eq!(
        trace,
        vec![
            "start:a", "start:b", "start:s", "start:c", "start:d", "run:a", "run:b", "done:b",
            "end:b", "done:a", "end:a", "run:s", "done:s", "end:s", "run:c", "run:d", "done:d",
            "end:d", "done:c", "end:c", "result:a", "result:b", "result:s", "result:c", "result:d",
        ]
    );
}
