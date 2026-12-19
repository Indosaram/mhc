//! Port of senpi packages/agent/test/agent-loop-transport-silence.test.ts.
//!
//! senpi#4608 policy: a provider request that receives no bytes at all (no events, no `ping` events, no `:`
//! keep-alives) for the transport-silence bound is dead on a route that sends keep-alives while the model thinks, so
//! the attempt ends with a retryable stall. Every route shows a status once bytes have stopped for 15 s, cleared by
//! the next byte. Time is tokio's paused clock, so every instant below is exact.

use crate::support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use maho_agent::transport_silence::TransportSilenceStatus;
use maho_agent::{
    Agent, AgentMessage, AgentOptions, AgentPromptInput, PartialAgentState, StreamFn,
};
use maho_ai::model::Model;
use maho_ai::types::{AssistantMessage, AssistantMessageEvent, StopReason};
use maho_ai::utils::event_stream::AssistantMessageEventStream;
use support::{assistant, done_reason, test_model, text_block};
use tokio::time::Instant;

const BOUND_MS: u64 = 60_000;
const NOTICE_MS: u64 = 15_000;

type KeepAlive = Arc<dyn Fn() + Send + Sync>;
type Statuses = Arc<Mutex<Vec<(Instant, Option<i64>)>>>;

fn model(api: &str, base_url: &str) -> Model {
    Model {
        api: api.to_owned(),
        base_url: base_url.to_owned(),
        ..test_model()
    }
}

struct Turn {
    agent: Agent,
    stream: AssistantMessageEventStream,
    statuses: Statuses,
    requested: tokio::sync::oneshot::Receiver<(Instant, KeepAlive)>,
    running: tokio::task::JoinHandle<()>,
}

fn start_turn(target: Model, transport_silence_timeout_ms: u64) -> Turn {
    let stream = AssistantMessageEventStream::assistant();
    let served = stream.clone();
    let (requested_tx, requested) = tokio::sync::oneshot::channel();
    let requested_tx = Mutex::new(Some(requested_tx));
    let stream_fn: StreamFn = Arc::new(move |_model, _context, options| {
        let activity = options.and_then(|options| options.simple.stream.on_transport_activity);
        let keep_alive: KeepAlive = Arc::new(move || {
            if let Some(activity) = &activity {
                activity();
            }
        });
        if let Some(sender) = requested_tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = sender.send((Instant::now(), keep_alive));
        }
        served.clone()
    });
    let agent = Agent::new(AgentOptions {
        initial_state: Some(PartialAgentState {
            model: Some(target),
            ..PartialAgentState::default()
        }),
        transport_silence_timeout_ms: Some(transport_silence_timeout_ms),
        stream_fn: Some(stream_fn),
        ..AgentOptions::default()
    });
    let statuses: Statuses = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&statuses);
    agent.on_transport_silence(Arc::new(move |status: TransportSilenceStatus| {
        sink.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((Instant::now(), status.silent_since));
    }));
    let runner = agent.clone();
    let running =
        tokio::spawn(async move { runner.prompt(AgentPromptInput::text("fixture")).await });
    Turn {
        agent,
        stream,
        statuses,
        requested,
        running,
    }
}

fn answer(stream: &AssistantMessageEventStream) {
    stream.push(AssistantMessageEvent::Start {
        partial: assistant(Vec::new(), StopReason::Stop),
    });
    stream.push(AssistantMessageEvent::Done {
        reason: done_reason(StopReason::Stop),
        message: assistant(vec![text_block("answer")], StopReason::Stop),
    });
}

fn last_assistant(agent: &Agent) -> AssistantMessage {
    agent
        .state()
        .messages()
        .last()
        .and_then(AgentMessage::as_assistant)
        .cloned()
        .expect("the turn ended with an assistant message")
}

fn statuses(turn: &Turn) -> Vec<(Instant, Option<i64>)> {
    turn.statuses
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

#[tokio::test(start_paused = true)]
async fn ends_a_silent_request_on_a_keep_alive_route_with_a_stall_showing_the_wait_from_15_s() {
    let mut turn = start_turn(
        model("anthropic-messages", "https://api.anthropic.com"),
        BOUND_MS,
    );
    let (requested_at, _keep_alive) = (&mut turn.requested).await.expect("request sent");
    (&mut turn.running).await.expect("the turn settles");
    assert_eq!(
        Instant::now() - requested_at,
        Duration::from_millis(BOUND_MS)
    );
    let message = last_assistant(&turn.agent);
    assert_eq!(message.stop_reason, StopReason::Error);
    assert_eq!(
        message.error_message.as_deref(),
        Some(
            "Provider transport went silent and timed out after 60000ms (raise transportSilenceTimeoutMs: retry.provider.transportSilenceTimeoutMs in senpi settings; 0 disables)"
        )
    );
    let shown = statuses(&turn);
    assert_eq!(shown.len(), 2);
    assert_eq!(shown[0].0 - requested_at, Duration::from_millis(NOTICE_MS));
    assert!(shown[0].1.is_some());
    assert_eq!(shown[1].1, None);
}

#[tokio::test(start_paused = true)]
async fn keeps_a_request_alive_through_10_minutes_of_keep_alives_and_clears_the_wait_on_the_next_byte()
 {
    let mut turn = start_turn(
        model("anthropic-messages", "https://api.anthropic.com"),
        BOUND_MS,
    );
    let (_, keep_alive) = (&mut turn.requested).await.expect("request sent");
    for _ in 0..60 {
        tokio::time::sleep(Duration::from_secs(10)).await;
        keep_alive();
    }
    assert!(statuses(&turn).is_empty());
    let quiet_from = Instant::now();
    tokio::time::sleep(Duration::from_millis(NOTICE_MS + 5_000)).await;
    keep_alive();
    let shown = statuses(&turn);
    assert_eq!(shown.len(), 2);
    assert_eq!(shown[0].0 - quiet_from, Duration::from_millis(NOTICE_MS));
    assert!(shown[0].1.is_some());
    assert_eq!(shown[1].1, None);
    assert!(!turn.running.is_finished());
    answer(&turn.stream);
    (&mut turn.running).await.expect("the turn settles");
    assert_eq!(last_assistant(&turn.agent).stop_reason, StopReason::Stop);
    assert_eq!(statuses(&turn).len(), 2);
}

async fn shows_the_wait_but_does_not_end_the_request(target: Model, bound: u64) {
    let mut turn = start_turn(target, bound);
    let (requested_at, _) = (&mut turn.requested).await.expect("request sent");
    tokio::time::sleep(Duration::from_millis(BOUND_MS * 2)).await;
    assert!(!turn.running.is_finished());
    let shown = statuses(&turn);
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0].0 - requested_at, Duration::from_millis(NOTICE_MS));
    assert!(shown[0].1.is_some());
    answer(&turn.stream);
    (&mut turn.running).await.expect("the turn settles");
    assert_eq!(last_assistant(&turn.agent).stop_reason, StopReason::Stop);
    let shown = statuses(&turn);
    assert_eq!(shown.len(), 2);
    assert_eq!(shown[1].1, None);
}

#[tokio::test(start_paused = true)]
async fn shows_the_wait_but_does_not_end_the_request_on_a_gateway_not_known_to_send_keep_alives() {
    shows_the_wait_but_does_not_end_the_request(
        model("openai-completions", "https://gateway.example/v1"),
        BOUND_MS,
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn shows_the_wait_but_does_not_end_the_request_on_a_keep_alive_route_with_the_bound_disabled()
{
    shows_the_wait_but_does_not_end_the_request(
        model("anthropic-messages", "https://api.anthropic.com"),
        0,
    )
    .await;
}
