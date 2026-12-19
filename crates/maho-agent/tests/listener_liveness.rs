//! Port of senpi packages/agent/test/listener-liveness.test.ts: bounded ordered `Agent::subscribe` listeners
//! (senpi#4054). Time is tokio's paused clock, so every elapsed duration below is exact.

use crate::support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use maho_agent::{Agent, AgentEvent, AgentMessage, AgentOptions, AgentPromptInput, StreamFn};
use maho_ai::types::{AssistantFailureSource, AssistantMessage, StopReason};
use support::{assistant, message_stream, text_block};
use tokio::time::Instant;

fn make_agent() -> Agent {
    let stream_fn: StreamFn = Arc::new(|_model, _context, _options| {
        message_stream(assistant(vec![text_block("done")], StopReason::Stop))
    });
    Agent::new(AgentOptions {
        listener_timeout_ms: Some(100),
        stream_fn: Some(stream_fn),
        ..AgentOptions::default()
    })
}

fn last_assistant(agent: &Agent) -> AssistantMessage {
    agent
        .state()
        .messages()
        .last()
        .and_then(AgentMessage::as_assistant)
        .cloned()
        .expect("the run ended with an assistant message")
}

#[tokio::test(start_paused = true)]
async fn settles_a_timed_out_listener_as_a_local_failure_and_accepts_another_prompt() {
    let agent = make_agent();
    let ends = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&ends);
    agent.subscribe(Arc::new(move |event, _signal| {
        let held = matches!(event, AgentEvent::AgentEnd { .. })
            && counter.fetch_add(1, Ordering::SeqCst) == 0;
        Box::pin(async move {
            if held {
                std::future::pending::<()>().await;
            }
        })
    }));
    let started = Instant::now();
    tokio::time::timeout(
        Duration::from_secs(1),
        agent.prompt(AgentPromptInput::text("first")),
    )
    .await
    .expect("the listener budget ends the held agent_end");
    assert_eq!(Instant::now() - started, Duration::from_millis(100));
    assert!(!agent.state().is_streaming);
    let failure = last_assistant(&agent);
    assert_eq!(failure.stop_reason, StopReason::Error);
    assert_eq!(failure.failure_source, Some(AssistantFailureSource::Local));
    assert_eq!(
        failure.error_message.as_deref(),
        Some("Agent subscriber subscriber #1 timed out during agent_end after 100ms")
    );

    agent.prompt(AgentPromptInput::text("second")).await;
    assert!(!agent.state().is_streaming);
    assert_eq!(last_assistant(&agent).stop_reason, StopReason::Stop);
    assert_eq!(
        ends.load(Ordering::SeqCst),
        2,
        "the timed-out listener sat out its run's failure events and is awaited again in the next run"
    );
}

#[tokio::test(start_paused = true)]
async fn releases_a_held_listener_without_advancing_to_its_deadline() {
    let agent = make_agent();
    let (entered_tx, entered) = tokio::sync::oneshot::channel::<()>();
    let entered_tx = Mutex::new(Some(entered_tx));
    agent.subscribe(Arc::new(move |event, _signal| {
        let sender = matches!(event, AgentEvent::AgentEnd { .. })
            .then(|| entered_tx.lock().unwrap().take())
            .flatten();
        Box::pin(async move {
            if let Some(sender) = sender {
                let _ = sender.send(());
                std::future::pending::<()>().await;
            }
        })
    }));
    let started = Instant::now();
    let runner = agent.clone();
    let prompt = tokio::spawn(async move { runner.prompt(AgentPromptInput::text("first")).await });
    entered.await.expect("the listener holds agent_end");
    assert_eq!(agent.release_held_listeners(), 1);
    prompt.await.expect("the run settles");
    assert_eq!(Instant::now(), started);
    assert!(!agent.state().is_streaming);
    assert_eq!(last_assistant(&agent).stop_reason, StopReason::Stop);
}

#[tokio::test(start_paused = true)]
async fn preserves_subscription_order_for_a_slow_listener_inside_its_budget() {
    let agent = make_agent();
    let order: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
    let first = Arc::clone(&order);
    agent.subscribe(Arc::new(move |event, _signal| {
        let first = Arc::clone(&first);
        Box::pin(async move {
            if matches!(event, AgentEvent::AgentEnd { .. }) {
                tokio::time::sleep(Duration::from_millis(99)).await;
                first.lock().unwrap().push("first");
            }
        })
    }));
    let second = Arc::clone(&order);
    agent.subscribe(Arc::new(move |event, _signal| {
        if matches!(event, AgentEvent::AgentEnd { .. }) {
            second.lock().unwrap().push("second");
        }
        Box::pin(async {})
    }));
    let started = Instant::now();
    agent.prompt(AgentPromptInput::text("first")).await;
    assert_eq!(Instant::now() - started, Duration::from_millis(99));
    assert_eq!(*order.lock().unwrap(), vec!["first", "second"]);
    assert_eq!(last_assistant(&agent).stop_reason, StopReason::Stop);
}

#[tokio::test(start_paused = true)]
async fn an_unbounded_subscriber_outlives_the_budget_without_failing_the_run_or_being_released() {
    let agent = make_agent();
    let (entered_tx, entered) = tokio::sync::oneshot::channel::<()>();
    let entered_tx = Mutex::new(Some(entered_tx));
    agent.subscribe_unbounded(Arc::new(move |event, _signal| {
        let sender = matches!(event, AgentEvent::AgentEnd { .. })
            .then(|| entered_tx.lock().unwrap().take())
            .flatten();
        Box::pin(async move {
            if let Some(sender) = sender {
                let _ = sender.send(());
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        })
    }));
    let started = Instant::now();
    let runner = agent.clone();
    let prompt = tokio::spawn(async move { runner.prompt(AgentPromptInput::text("first")).await });
    entered.await.expect("the subscriber holds agent_end");
    assert_eq!(agent.release_held_listeners(), 0);
    prompt.await.expect("the run settles");
    assert_eq!(Instant::now() - started, Duration::from_millis(250));
    assert_eq!(last_assistant(&agent).stop_reason, StopReason::Stop);
}
