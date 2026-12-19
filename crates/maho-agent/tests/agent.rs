use crate::support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use maho_agent::{
    Agent, AgentContinuationOptions, AgentEvent, AgentMessage, AgentOptions, AgentPromptInput,
    AgentTool, AgentTurnDecision, PartialAgentState, PendingQueue, StreamFn,
};
use maho_ai::types::{ModelThinkingLevel, StopReason, Usage};
use maho_ai::utils::abort::{AbortReason, AbortSignal};
use maho_ai::utils::event_stream::AssistantMessageEventStream;
use support::{
    assistant, message_stream, scripted_stream_fn, test_model, text_block, user_message,
};

fn unused_stream_fn() -> StreamFn {
    Arc::new(|_model, _context, _options| {
        message_stream(assistant(vec![text_block("ok")], StopReason::Stop))
    })
}

fn agent_with(stream_fn: StreamFn) -> Agent {
    Agent::new(AgentOptions {
        stream_fn: Some(stream_fn),
        ..AgentOptions::default()
    })
}

#[test]
fn creates_an_agent_with_default_state() {
    let agent = agent_with(unused_stream_fn());
    let state = agent.state();
    assert_eq!(state.system_prompt, "");
    assert_eq!(state.thinking_level, ModelThinkingLevel::Off);
    assert!(state.tools().is_empty());
    assert!(state.messages().is_empty());
    assert!(!state.is_streaming);
    assert!(state.streaming_message.is_none());
    assert!(state.pending_tool_calls.is_empty());
    assert!(state.error_message.is_none());
}

#[test]
fn creates_an_agent_with_custom_initial_state() {
    let model = test_model();
    let agent = Agent::new(AgentOptions {
        stream_fn: Some(unused_stream_fn()),
        initial_state: Some(PartialAgentState {
            system_prompt: Some("You are a helpful assistant.".to_owned()),
            model: Some(model.clone()),
            thinking_level: Some(ModelThinkingLevel::Low),
            ..PartialAgentState::default()
        }),
        ..AgentOptions::default()
    });
    let state = agent.state();
    assert_eq!(state.system_prompt, "You are a helpful assistant.");
    assert_eq!(state.model.id, model.id);
    assert_eq!(state.thinking_level, ModelThinkingLevel::Low);
}

#[test]
fn subscribes_and_unsubscribes_without_emitting_on_subscribe() {
    let agent = agent_with(unused_stream_fn());
    let count = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&count);
    let subscription = agent.subscribe(Arc::new(move |_event, _signal| {
        counter.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {})
    }));
    assert_eq!(count.load(Ordering::SeqCst), 0);
    agent.set_system_prompt("Test prompt");
    assert_eq!(count.load(Ordering::SeqCst), 0);
    assert_eq!(agent.state().system_prompt, "Test prompt");
    agent.unsubscribe(&subscription);
    agent.set_system_prompt("Another prompt");
    assert_eq!(count.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn emits_full_lifecycle_events_for_thrown_run_failures() {
    let failing: StreamFn = Arc::new(|_model, _context, _options| {
        let stream = AssistantMessageEventStream::assistant();
        stream.fail(maho_ai::utils::event_stream::StreamError::new(
            "provider exploded",
        ));
        stream
    });
    let agent = agent_with(failing);
    let events: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = Arc::clone(&events);
    agent.subscribe(Arc::new(move |event, _signal| {
        sink.lock()
            .unwrap()
            .push(support::event_name(&event).to_owned());
        Box::pin(async {})
    }));

    agent.prompt(AgentPromptInput::text("hello")).await;

    assert_eq!(
        *events.lock().unwrap(),
        vec![
            "agent_start",
            "turn_start",
            "message_start",
            "message_end",
            "message_start",
            "message_end",
            "turn_end",
            "agent_end",
        ]
    );
    let state = agent.state();
    let last = state
        .messages()
        .last()
        .and_then(AgentMessage::as_assistant)
        .expect("assistant message");
    assert_eq!(last.stop_reason, StopReason::Error);
    assert_eq!(last.error_message.as_deref(), Some("provider exploded"));
    assert_eq!(state.error_message.as_deref(), Some("provider exploded"));
}

#[tokio::test]
async fn passes_the_active_abort_signal_to_subscribers() {
    let agent = agent_with(scripted_stream_fn(vec![assistant(
        vec![text_block("ok")],
        StopReason::Stop,
    )]));
    let seen = Arc::new(std::sync::Mutex::new(Vec::<bool>::new()));
    let sink = Arc::clone(&seen);
    agent.subscribe(Arc::new(move |_event, signal: AbortSignal| {
        sink.lock().unwrap().push(signal.aborted());
        Box::pin(async {})
    }));
    agent.prompt(AgentPromptInput::text("hello")).await;
    let observed = seen.lock().unwrap().clone();
    assert!(!observed.is_empty());
    assert!(observed.iter().all(|aborted| !aborted));
}

#[tokio::test]
async fn steer_and_follow_up_queue_messages() {
    let agent = agent_with(scripted_stream_fn(vec![assistant(
        vec![text_block("ok")],
        StopReason::Stop,
    )]));
    assert!(!agent.has_queued_messages());
    agent.steer(user_message("steering"));
    assert!(agent.has_queued_messages());
    agent.clear_steering_queue();
    assert!(!agent.has_queued_messages());
    agent.follow_up(user_message("follow-up"));
    assert!(agent.has_queued_messages());
    agent.clear_follow_up_queue();
    assert!(!agent.has_queued_messages());
    agent.steer(user_message("a"));
    agent.follow_up(user_message("b"));
    agent.clear_all_queues();
    assert!(!agent.has_queued_messages());
}

#[tokio::test]
async fn abort_marks_the_active_run_signal_aborted() {
    let agent = agent_with(unused_stream_fn());
    assert!(agent.signal().is_none());
    agent.abort(None);
    assert!(agent.signal().is_none());
}

/// A stream function that reports when the run has started and then never emits a terminal event,
/// so the test can observe the in-flight run deterministically (no sleeps).
struct HangingRun {
    stream_fn: StreamFn,
    started: tokio::sync::oneshot::Receiver<()>,
    stream: AssistantMessageEventStream,
}

fn hanging_run() -> HangingRun {
    let (started_tx, started) = tokio::sync::oneshot::channel();
    let started_tx = std::sync::Mutex::new(Some(started_tx));
    let stream = AssistantMessageEventStream::assistant();
    let created = stream.clone();
    let stream_fn: StreamFn = Arc::new(move |_model, _context, _options| {
        created.push(maho_ai::types::AssistantMessageEvent::Start {
            partial: assistant(Vec::new(), StopReason::Pending),
        });
        if let Some(sender) = started_tx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            let _ = sender.send(());
        }
        created.clone()
    });
    HangingRun {
        stream_fn,
        started,
        stream,
    }
}

#[tokio::test]
async fn reset_while_processing_panics() {
    let run = hanging_run();
    let agent = agent_with(run.stream_fn);
    let runner = agent.clone();
    let task = tokio::spawn(async move { runner.prompt(AgentPromptInput::text("hello")).await });
    run.started.await.expect("run started");
    let resetter = agent.clone();
    let reset_task = tokio::spawn(async move { resetter.reset() });
    let outcome = reset_task.await;
    agent.abort(None);
    run.stream.end(None);
    let _ = task.await;
    assert!(outcome.is_err(), "reset while processing must panic");
}

#[tokio::test]
async fn prompt_while_streaming_panics() {
    let run = hanging_run();
    let agent = agent_with(run.stream_fn);
    let runner = agent.clone();
    let task = tokio::spawn(async move { runner.prompt(AgentPromptInput::text("first")).await });
    run.started.await.expect("run started");
    let second = agent.clone();
    let second_task =
        tokio::spawn(async move { second.prompt(AgentPromptInput::text("second")).await });
    let outcome = second_task.await;
    agent.abort(None);
    run.stream.end(None);
    let _ = task.await;
    assert!(
        outcome.is_err(),
        "a second prompt while streaming must panic"
    );
}

#[tokio::test]
async fn set_tools_and_messages_round_trip() {
    let agent = agent_with(unused_stream_fn());
    let tool: AgentTool = support::result_tool("noop", maho_agent::AgentToolResult::text("ok"));
    agent.set_tools(vec![tool]);
    assert_eq!(agent.state().tools().len(), 1);
    agent.set_messages(vec![user_message("hi")]);
    assert_eq!(agent.state().messages().len(), 1);
    agent.set_model(test_model());
    assert_eq!(agent.state().model.id, "mock");
}

#[tokio::test]
async fn continue_run_without_messages_is_refused() {
    let agent = agent_with(unused_stream_fn());
    assert_eq!(
        agent
            .continue_run(AgentContinuationOptions::default())
            .await,
        Err(maho_agent::AgentContinueError::NoMessages)
    );
}

#[tokio::test]
async fn continue_run_from_assistant_tail_without_queue_is_refused() {
    let agent = agent_with(unused_stream_fn());
    agent.set_messages(vec![
        user_message("hi"),
        AgentMessage::Llm(maho_ai::types::Message::Assistant(std::sync::Arc::new(
            assistant(vec![text_block("done")], StopReason::Stop),
        ))),
    ]);
    assert_eq!(
        agent
            .continue_run(AgentContinuationOptions::default())
            .await,
        Err(maho_agent::AgentContinueError::AssistantTail)
    );
    assert_eq!(
        agent
            .continue_with_queued_messages(AgentContinuationOptions::default())
            .await,
        Err(maho_agent::AgentContinueError::AssistantTail)
    );
}

#[tokio::test]
async fn session_id_and_timeouts_round_trip() {
    let agent = agent_with(unused_stream_fn());
    assert!(agent.session_id().is_none());
    agent.set_session_id(Some("session-1".to_owned()));
    assert_eq!(agent.session_id().as_deref(), Some("session-1"));
    agent.set_timeout_ms(Some(1234));
    assert_eq!(agent.timeout_ms(), Some(1234));
    agent.set_stream_start_timeout_ms(Some(50));
    assert_eq!(agent.stream_start_timeout_ms(), Some(50));
    agent.set_max_retry_delay_ms(Some(7));
    assert_eq!(agent.max_retry_delay_ms(), Some(7));
    let _ = Usage::default();
}

#[tokio::test]
async fn peek_and_remove_queued_messages() {
    let agent = agent_with(unused_stream_fn());
    let steering = user_message("steering");
    let follow_up = user_message("follow_up");
    agent.steer(steering.clone());
    agent.follow_up(follow_up.clone());

    // Without all: previews only the next queue batch (steering first)
    assert_eq!(agent.peek_queued_messages(false), vec![steering.clone()]);
    // With all: returns both queues combined without consuming
    assert_eq!(
        agent.peek_queued_messages(true),
        vec![steering.clone(), follow_up.clone()]
    );
    // Messages remain queued after peek
    assert!(agent.has_queued_messages());

    // remove_queued_message removes the target message
    assert!(agent.remove_queued_message(&steering));
    assert_eq!(agent.peek_queued_messages(false), vec![follow_up.clone()]);
    assert!(!agent.remove_queued_message(&steering));
    assert!(agent.remove_queued_message(&follow_up));
    assert_eq!(agent.peek_queued_messages(true), Vec::<AgentMessage>::new());
    assert!(!agent.has_queued_messages());
}

#[tokio::test]
async fn finish_turn_end_suppresses_queue_drain() {
    // Steering is consumed as input to the first turn, so it is not the observable
    // marker here. The follow-up message is: without suppression the post-run drain
    // would start a second turn and consume it.
    let calls = Arc::new(AtomicUsize::new(0));
    let scripted = scripted_stream_fn(vec![assistant(
        vec![text_block("assistant response")],
        StopReason::Stop,
    )]);
    let stream_fn: StreamFn = {
        let calls = calls.clone();
        Arc::new(move |model, context, options| {
            calls.fetch_add(1, Ordering::SeqCst);
            scripted(model, context, options)
        })
    };
    let agent = Agent::new(AgentOptions {
        stream_fn: Some(stream_fn),
        finish_turn: Some(Arc::new(|_context, _signal| {
            Box::pin(async { Some(AgentTurnDecision::End) })
        })),
        ..AgentOptions::default()
    });

    agent.steer(user_message("steering"));
    let follow_up = user_message("follow_up");
    agent.follow_up(follow_up.clone());

    agent.prompt(AgentPromptInput::text("user prompt")).await;

    // AgentTurnDecision::End suppressed the post-run queue drain, so no second turn
    // ran and the follow-up message is still owned by the queue.
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(agent.has_queued_messages());
    assert_eq!(agent.peek_queued_messages(true), vec![follow_up.clone()]);
    // The steering queue is empty, so the next batch is the follow-up queue.
    assert_eq!(agent.peek_queued_messages(false), vec![follow_up]);
}

#[tokio::test]
async fn abandon_run_without_an_active_run_reports_false() {
    let agent = agent_with(unused_stream_fn());
    assert!(
        !agent
            .abandon_run(AbortReason::new("Error", "nothing to abandon"))
            .await
    );
}

/// senpi#8804: a subscriber that ignores the abort holds the run; abandoning it emits the aborted terminal events,
/// frees the agent, drops the abandoned loop's late events and leaves queued input queued.
#[tokio::test]
async fn abandon_run_terminalizes_a_held_run_and_keeps_queued_input() {
    let run = hanging_run();
    let agent = agent_with(run.stream_fn);
    let events: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (entered_tx, entered) = tokio::sync::oneshot::channel::<()>();
    let entered_tx = std::sync::Mutex::new(Some(entered_tx));
    let sink = Arc::clone(&events);
    agent.subscribe(Arc::new(move |event, _signal| {
        sink.lock()
            .unwrap()
            .push(support::event_name(&event).to_owned());
        let holds = matches!(
            &event,
            AgentEvent::MessageStart { message, .. } if message.as_assistant().is_some()
        );
        let sender = holds.then(|| entered_tx.lock().unwrap().take()).flatten();
        Box::pin(async move {
            if let Some(sender) = sender {
                let _ = sender.send(());
                std::future::pending::<()>().await;
            }
        })
    }));
    let assistant_starts: Arc<std::sync::Mutex<Vec<StopReason>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let later_sink = Arc::clone(&assistant_starts);
    agent.subscribe(Arc::new(move |event, _signal| {
        if let AgentEvent::MessageStart { message, .. } = &event
            && let Some(assistant) = message.as_assistant()
        {
            later_sink.lock().unwrap().push(assistant.stop_reason);
        }
        Box::pin(async {})
    }));
    let runner = agent.clone();
    let abandoned =
        tokio::spawn(async move { runner.prompt(AgentPromptInput::text("hello")).await });
    entered
        .await
        .expect("the subscriber holds the assistant stream");
    let steer = user_message("steer");
    let later = user_message("later");
    agent.steer(steer.clone());
    agent.follow_up(later.clone());

    assert!(
        agent
            .abandon_run(AbortReason::new("Error", "turn abandoned"))
            .await
    );
    assert!(!agent.state().is_streaming);
    agent.wait_for_idle().await;
    let terminal = agent
        .state()
        .messages()
        .last()
        .and_then(AgentMessage::as_assistant)
        .cloned()
        .expect("terminal assistant message");
    assert_eq!(terminal.stop_reason, StopReason::Aborted);
    assert_eq!(terminal.error_message.as_deref(), Some("turn abandoned"));
    let events_at_abandon = events.lock().unwrap().clone();
    assert_eq!(
        events_at_abandon[events_at_abandon.len() - 4..],
        ["message_start", "message_end", "turn_end", "agent_end"]
    );
    let messages_at_abandon = agent.message_count();

    abandoned.await.expect("the released loop winds down");
    assert_eq!(*events.lock().unwrap(), events_at_abandon);
    assert_eq!(agent.message_count(), messages_at_abandon);
    assert_eq!(agent.queued_messages(PendingQueue::Steering), vec![steer]);
    assert_eq!(agent.queued_messages(PendingQueue::FollowUp), vec![later]);
    assert!(!agent.state().is_streaming);
    assert_eq!(
        *assistant_starts.lock().unwrap(),
        [StopReason::Aborted],
        "the abandoned loop's held message_start must not reach the next subscriber once released"
    );
}
