//! Port of senpi packages/agent/src/agent.ts.
//!
//! Stateful wrapper around the low-level agent loop. The TS class is shared by reference and
//! mutates its own fields from concurrent callbacks, so this port keeps the same shape with an
//! `Arc<AgentInner>` and interior mutability: `Agent` is a cheap clone of that handle.

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use maho_ai::model::Model;
use maho_ai::types::{
    ContentBlock, ImageContent, Message, ModelThinkingLevel, OnPayload, OnResponse,
    ProviderRequestOptions, SimpleStreamOptions, ThinkingBudgets, ThinkingSelection, Transport,
    Usage, UsageCost, UserContent, UserMessage,
};
use maho_ai::utils::abort::{AbortController, AbortReason, AbortSignal};

use crate::agent_loop::{
    AgentEventSink, AgentLoopError, build_provider_context, run_agent_loop, run_agent_loop_continue,
};
use crate::assistant_terminal_state::{
    AgentStreamError, create_terminal_failure_assistant_message, now_ms,
};
use crate::execution::prepared::memory_batch_store::open_memory_batch_store;
use crate::execution::tool_host::{
    AfterToolFreeze, ExecutionScope, ToolHost, WitnessRecorder, no_preflight_carry_fn,
};
use crate::step_commit::StepCommitFn;
use crate::stream_fn::get_default_stream_fn;
use crate::transport_silence::{OnTransportSilence, TransportSilenceStatus};
use crate::types::BatchStoreFactory;
use crate::types::{
    AfterToolCall, AfterToolCallContext, AfterToolCallResult, AgentContext, AgentEvent,
    AgentLoopConfig, AgentLoopTurnUpdate, AgentMessage, AgentState, AgentTool, BeforeToolCall,
    BeforeToolCallContext, BeforeToolCallResult, ConvertToLlm, CursorExecHandlersConfig, GetApiKey,
    PendingQueue, PrepareNextTurnContext, QueueMode, ResolveUnknownToolCall,
    ShouldStopAfterTurnContext, StreamFn, ToolExecutionMode, TransformContext,
    model_thinking_level_to_reasoning, parse_thinking_level,
};

/// \`shouldStopAfterTurn\` as the host passes it: it also receives the active run signal.
pub type ShouldStopAfterTurnWithSignal = Arc<
    dyn Fn(
            ShouldStopAfterTurnContext,
            Option<AbortSignal>,
        ) -> maho_ai::types::BoxFuture<'static, bool>
        + Send
        + Sync,
>;

/// \`prepareNextTurn\` as the host passes it: it receives only the active run signal.
pub type PrepareNextTurnWithoutContext = Arc<
    dyn Fn(Option<AbortSignal>) -> maho_ai::types::BoxFuture<'static, Option<AgentLoopTurnUpdate>>
        + Send
        + Sync,
>;

/// \`prepareNextTurnWithContext\` as the host passes it: it also receives the active run signal.
pub type PrepareNextTurnWithContext = Arc<
    dyn Fn(
            PrepareNextTurnContext,
            Option<AbortSignal>,
        ) -> maho_ai::types::BoxFuture<'static, Option<AgentLoopTurnUpdate>>
        + Send
        + Sync,
>;

pub type AgentListener =
    Arc<dyn Fn(AgentEvent, AbortSignal) -> maho_ai::types::BoxFuture<'static, ()> + Send + Sync>;

pub type QueuedDrain = Arc<dyn Fn() -> Vec<AgentMessage> + Send + Sync>;

pub struct QueuedGiveBack {
    pub restorable: Arc<dyn Fn() -> bool + Send + Sync>,
    pub restore: Arc<dyn Fn() -> bool + Send + Sync>,
}

pub trait QueuedInputPort: Send + Sync {
    fn claim(
        &self,
        queue: PendingQueue,
        drain: QueuedDrain,
    ) -> maho_ai::types::BoxFuture<'static, Vec<AgentMessage>>;
    fn release(
        &self,
        queue: PendingQueue,
        messages: Vec<AgentMessage>,
        give_back: QueuedGiveBack,
    ) -> maho_ai::types::BoxFuture<'static, ()>;
    fn commit_consumption(
        &self,
        queue: PendingQueue,
        messages: Vec<AgentMessage>,
    ) -> maho_ai::types::BoxFuture<'static, Result<(), String>>;
}

fn default_convert_to_llm(messages: Vec<AgentMessage>) -> Vec<Message> {
    messages
        .into_iter()
        .filter(|message| {
            matches!(
                message.role(),
                "system" | "user" | "assistant" | "toolResult" | "configurationUpdate"
            )
        })
        .map(AgentMessage::into_llm)
        .collect()
}

fn empty_usage() -> Usage {
    Usage {
        context_usage: None,
        cost_unknown: None,
        input: 0,
        output: 0,
        cache_read: 0,
        cache_write: 0,
        cache_write_1h: None,
        reasoning: None,
        total_tokens: 0,
        cost: UsageCost::default(),
    }
}

pub(crate) fn default_model() -> Model {
    Model {
        id: "unknown".to_owned(),
        name: "unknown".to_owned(),
        api: "unknown".to_owned(),
        provider: "unknown".to_owned(),
        base_url: String::new(),
        reasoning: false,
        default_thinking_level: None,
        thinking_level_map: None,
        input: Vec::new(),
        cost: maho_ai::types::ModelCost {
            unknown: None,
            effective_rates: None,
            input: 0.0,
            output: 0.0,
            cache_read: 0.0,
            cache_write: 0.0,
            tiers: None,
        },
        context_window: 0,
        max_tokens: 0,
        sampling_params: None,
        headers: None,
        cache_retention: None,
        prompt_cache: None,
        supports_assistant_prefill: None,
        upstream_model_id: None,
        deprecated: None,
        service_tier: None,
        recover_text_tool_calls: None,
        compat: None,
        input_limits: None,
    }
}

/// \`Partial<Omit<AgentState, "pendingToolCalls" | "isStreaming" | "streamingMessage" | "errorMessage">>\`.
#[derive(Clone, Default)]
pub struct PartialAgentState {
    pub system_prompt: Option<String>,
    pub system_prompt_stable_prefix: Option<String>,
    pub model: Option<Model>,
    pub thinking_level: Option<ModelThinkingLevel>,
    pub thinking_selection: Option<ThinkingSelection>,
    pub reasoning_baseline: Option<String>,
    pub tools: Option<Vec<AgentTool>>,
    pub declared_tools: Option<Vec<AgentTool>>,
    pub messages: Option<Vec<AgentMessage>>,
}

/// Options for constructing an [`Agent`].
#[derive(Default)]
pub struct AgentOptions {
    /// Construction-time channel for senpi's session layer only.
    pub internal_channel: Option<crate::internal_events::InternalAgentChannel>,
    pub initial_state: Option<PartialAgentState>,
    pub convert_to_llm: Option<ConvertToLlm>,
    pub transform_context: Option<TransformContext>,
    pub stream_fn: Option<StreamFn>,
    pub get_api_key: Option<GetApiKey>,
    pub on_payload: Option<OnPayload>,
    pub on_response: Option<OnResponse>,
    pub before_tool_call: Option<BeforeToolCall>,
    pub after_tool_call: Option<AfterToolCall>,
    pub should_stop_after_turn: Option<ShouldStopAfterTurnWithSignal>,
    pub finish_turn: Option<crate::types::FinishTurn>,
    pub prepare_request: Option<crate::types::PrepareRequest>,
    pub queued_input_port: Option<Arc<dyn QueuedInputPort>>,
    pub prepare_next_turn: Option<PrepareNextTurnWithoutContext>,
    pub prepare_next_turn_with_context: Option<PrepareNextTurnWithContext>,
    pub steering_mode: Option<QueueMode>,
    pub follow_up_mode: Option<QueueMode>,
    pub session_id: Option<String>,
    pub thinking_budgets: Option<ThinkingBudgets>,
    pub transport: Option<Transport>,
    pub timeout_ms: Option<u64>,
    pub stream_start_timeout_ms: Option<u64>,
    pub stream_keep_alive_timeout_ms: Option<u64>,
    /// Maximum time to await each raw subscriber; defaults to 60 seconds and must be positive.
    pub listener_timeout_ms: Option<u64>,
    /// Optional bound on a provider request that receives no bytes at all, on routes that send keep-alives.
    pub transport_silence_timeout_ms: Option<u64>,
    pub max_retry_delay_ms: Option<u64>,
    pub tool_execution: Option<ToolExecutionMode>,
    pub tool_host: Option<Arc<dyn ToolHost>>,
    pub batch_store_factory: Option<BatchStoreFactory>,
    pub after_tool_freeze: Option<AfterToolFreeze>,
    pub execution_scope: Option<ExecutionScope>,
    /// Makes each finished model step durable before the loop acts on it (hosted custody, C6 C.P3); unset on fused and split-local.
    pub commit_step: Option<StepCommitFn>,
    pub on_execution_pipeline: Option<WitnessRecorder>,
    pub removed_tool_hints: Option<BTreeMap<String, String>>,
    pub resolve_unknown_tool_call: Option<ResolveUnknownToolCall>,
    pub abort_server_side_fallback: Option<bool>,
    /// Cursor exec-channel tool handlers; see [`AgentLoopConfig::cursor_exec_handlers`].
    pub cursor_exec_handlers: Option<CursorExecHandlersConfig>,
}

/// Why a continuation could not start; the senpi `continue()` throws with these messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AgentContinueError {
    #[error("Agent is already processing. Wait for completion before continuing.")]
    AlreadyProcessing,
    #[error("No messages to continue from")]
    NoMessages,
    #[error("Cannot continue from message role: assistant")]
    AssistantTail,
}

#[derive(Clone, Default)]
pub struct AgentContinuationOptions {
    /// Keep queued steering and follow-up input out of the continuation's first provider request only.
    pub defer_queued_messages: Option<bool>,
    /// Override the provider stream idle timeout for the continuation's first provider request only.
    pub timeout_ms: Option<u64>,
    /// Override the provider stream-start timeout for the continuation's first provider request only.
    pub stream_start_timeout_ms: Option<u64>,
}

struct PendingMessageQueue {
    messages: Vec<AgentMessage>,
    clear_generation: u64,
    mode: QueueMode,
}

impl PendingMessageQueue {
    fn new(mode: QueueMode) -> Self {
        Self {
            messages: Vec::new(),
            clear_generation: 0,
            mode,
        }
    }

    fn enqueue(&mut self, message: AgentMessage) {
        self.messages.push(message);
    }

    fn has_items(&self) -> bool {
        !self.messages.is_empty()
    }

    fn clear_generation(&self) -> u64 {
        self.clear_generation
    }

    fn drain(&mut self) -> Vec<AgentMessage> {
        if self.mode == QueueMode::All {
            return std::mem::take(&mut self.messages);
        }
        if self.messages.is_empty() {
            return Vec::new();
        }
        let end = if is_background_notice(&self.messages[0]) {
            self.messages
                .iter()
                .take_while(|message| is_background_notice(message))
                .count()
        } else {
            1
        };
        self.messages.drain(..end).collect()
    }

    fn peek(&self) -> Vec<AgentMessage> {
        let mut snapshot = Self {
            messages: self.messages.clone(),
            clear_generation: self.clear_generation,
            mode: self.mode,
        };
        snapshot.drain()
    }

    fn prepend(&mut self, messages: Vec<AgentMessage>) {
        let mut combined = messages;
        combined.append(&mut self.messages);
        self.messages = combined;
    }

    fn remove(&mut self, message: &AgentMessage) -> bool {
        if let Some(index) = self.messages.iter().position(|m| m == message) {
            self.messages.remove(index);
            true
        } else {
            false
        }
    }

    /// senpi `PendingMessageQueue.remove/replace` by identity: Rust messages are values, so the `occurrence`-th
    /// equal message stands for that object. `None` removes it; false once it was drained.
    fn change_nth(
        &mut self,
        message: &AgentMessage,
        occurrence: usize,
        next: Option<AgentMessage>,
    ) -> bool {
        let Some(index) = self
            .messages
            .iter()
            .enumerate()
            .filter(|(_, m)| *m == message)
            .nth(occurrence)
            .map(|(index, _)| index)
        else {
            return false;
        };
        match next {
            Some(next) => self.messages[index] = next,
            None => {
                self.messages.remove(index);
            }
        }
        true
    }

    fn clear(&mut self) {
        self.messages.clear();
        self.clear_generation += 1;
    }
}

fn is_background_notice(message: &AgentMessage) -> bool {
    !matches!(
        message.role(),
        "system" | "user" | "assistant" | "toolResult"
    )
}

struct ActiveRun {
    completion: tokio::sync::watch::Sender<bool>,
    abort_controller: AbortController,
    suppress_queued_message_drain: bool,
    listeners: Arc<RunListeners>,
}

/// The run's subscriber waits (senpi#4054): waits it can release, subscribers it stopped awaiting, and the
/// subscriber timeout that failed it.
#[derive(Default)]
struct RunListeners {
    held: AtomicUsize,
    release: tokio::sync::Notify,
    abandon: tokio::sync::Notify,
    retired: Mutex<HashSet<u64>>,
    failure: Mutex<Option<String>>,
}

impl RunListeners {
    fn release_held(&self) -> usize {
        let held = self.held.load(Ordering::SeqCst);
        self.release.notify_waiters();
        held
    }

    /// The run was abandoned: release every held wait, the unbounded ones included.
    fn release_all(&self) {
        self.release.notify_waiters();
        self.abandon.notify_waiters();
    }
}

enum ListenerWait {
    Done,
    Released,
    TimedOut,
}

const DEFAULT_LISTENER_TIMEOUT_MS: u64 = 60_000;
const AGENT_LISTENER_TIMEOUT_ERROR_NAME: &str = "AgentListenerTimeoutError";

struct RunGuard<'a> {
    agent: &'a Agent,
    controller: &'a AbortController,
    finished: bool,
}

impl Drop for RunGuard<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.controller.abort(None);
        }
        self.agent.finish_run_if_active(&self.controller.signal());
    }
}

struct Listeners {
    next_id: u64,
    entries: Vec<(u64, AgentListener)>,
    unbounded: HashSet<u64>,
}

struct TransportSilenceListeners {
    next_id: u64,
    entries: Vec<(u64, OnTransportSilence)>,
}

/// Handle returned by [`Agent::on_transport_silence`]; pass it back to [`Agent::off_transport_silence`].
#[derive(Clone)]
pub struct TransportSilenceSubscription {
    id: u64,
}

/// Handle returned by [`Agent::subscribe`]; pass it back to [`Agent::unsubscribe`].
#[derive(Clone)]
pub struct AgentSubscription {
    id: u64,
}

impl AgentSubscription {
    pub fn id(&self) -> u64 {
        self.id
    }
}

struct AgentInner {
    /// Construction-only: there is no getter and no attach path.
    internal_channel: Option<crate::internal_events::InternalAgentChannel>,
    state: Mutex<AgentState>,
    listeners: Mutex<Listeners>,
    /// `listenerTimeoutMs`: read-only after construction, as in senpi.
    listener_timeout_ms: u64,
    transport_silence_listeners: Mutex<TransportSilenceListeners>,
    steering_queue: Mutex<PendingMessageQueue>,
    follow_up_queue: Mutex<PendingMessageQueue>,
    active_run: Mutex<Option<ActiveRun>>,
    last_run_error: Mutex<Option<AgentLoopError>>,
    settings: Mutex<AgentSettings>,
}

struct AgentSettings {
    convert_to_llm: ConvertToLlm,
    transform_context: Option<TransformContext>,
    stream_function: StreamFn,
    get_api_key: Option<GetApiKey>,
    on_payload: Option<OnPayload>,
    on_response: Option<OnResponse>,
    before_tool_call: Option<BeforeToolCall>,
    after_tool_call: Option<AfterToolCall>,
    should_stop_after_turn: Option<ShouldStopAfterTurnWithSignal>,
    finish_turn: Option<crate::types::FinishTurn>,
    prepare_request: Option<crate::types::PrepareRequest>,
    queued_input_port: Option<Arc<dyn QueuedInputPort>>,
    prepare_next_turn: Option<PrepareNextTurnWithoutContext>,
    prepare_next_turn_with_context: Option<PrepareNextTurnWithContext>,
    session_id: Option<String>,
    thinking_budgets: Option<ThinkingBudgets>,
    transport: Option<Transport>,
    timeout_ms: Option<u64>,
    stream_start_timeout_ms: Option<u64>,
    stream_keep_alive_timeout_ms: Option<u64>,
    transport_silence_timeout_ms: Option<u64>,
    max_retry_delay_ms: Option<u64>,
    tool_execution: ToolExecutionMode,
    tool_host: Option<Arc<dyn ToolHost>>,
    batch_store_factory: Option<BatchStoreFactory>,
    after_tool_freeze: Option<AfterToolFreeze>,
    execution_scope: ExecutionScope,
    commit_step: Option<StepCommitFn>,
    get_execution_scope: Option<Arc<dyn Fn() -> ExecutionScope + Send + Sync>>,
    on_execution_pipeline: Option<WitnessRecorder>,
    removed_tool_hints: BTreeMap<String, String>,
    resolve_unknown_tool_call: Option<ResolveUnknownToolCall>,
    abort_server_side_fallback: Option<bool>,
    cursor_exec_handlers: Option<CursorExecHandlersConfig>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Stateful wrapper around the low-level agent loop.
///
/// `Agent` owns the current transcript, emits lifecycle events, executes tools,
/// and exposes queueing APIs for steering and follow-up messages.
#[derive(Clone)]
pub struct Agent {
    inner: Arc<AgentInner>,
}

impl Agent {
    /// Construct an `Agent` with the package-entry prepared-pipeline defaults
    /// (`open_memory_batch_store()` and `no_preflight_carry_fn()`) when omitted.
    pub fn new(mut options: AgentOptions) -> Self {
        if options.batch_store_factory.is_none() {
            options.batch_store_factory = Some(open_memory_batch_store());
        }
        if options.after_tool_freeze.is_none() {
            options.after_tool_freeze = Some(no_preflight_carry_fn());
        }
        Self::new_core(options)
    }

    /// Construct the raw loop-core `Agent` without defaulting `batch_store_factory` or
    /// `after_tool_freeze` (fail-closed if omitted without `tool_host`).
    pub fn new_core(options: AgentOptions) -> Self {
        let listener_timeout_ms = options
            .listener_timeout_ms
            .unwrap_or(DEFAULT_LISTENER_TIMEOUT_MS);
        if listener_timeout_ms == 0 {
            panic!("listenerTimeoutMs must be positive and finite");
        }
        let initial_state = options.initial_state.clone().unwrap_or_default();
        let mut state = AgentState::new(
            initial_state.system_prompt.clone().unwrap_or_default(),
            initial_state.model.clone().unwrap_or_else(default_model),
        );
        state.system_prompt_stable_prefix = initial_state.system_prompt_stable_prefix.clone();
        state.thinking_level = initial_state
            .thinking_level
            .unwrap_or(ModelThinkingLevel::Off);
        state.thinking_selection = initial_state.thinking_selection.clone();
        state.reasoning_baseline = initial_state.reasoning_baseline.clone();
        state.declared_tools = initial_state.declared_tools.clone();
        state.set_tools(initial_state.tools.clone().unwrap_or_default());
        state.set_messages(initial_state.messages.clone().unwrap_or_default());

        let settings = AgentSettings {
            convert_to_llm: options.convert_to_llm.clone().unwrap_or_else(|| {
                Arc::new(|messages| Box::pin(async move { default_convert_to_llm(messages) }))
            }),
            transform_context: options.transform_context.clone(),
            stream_function: options
                .stream_fn
                .clone()
                .unwrap_or_else(get_default_stream_fn),
            get_api_key: options.get_api_key.clone(),
            on_payload: options.on_payload.clone(),
            on_response: options.on_response.clone(),
            before_tool_call: options.before_tool_call.clone(),
            after_tool_call: options.after_tool_call.clone(),
            should_stop_after_turn: options.should_stop_after_turn.clone(),
            finish_turn: options.finish_turn.clone(),
            prepare_request: options.prepare_request.clone(),
            queued_input_port: options.queued_input_port.clone(),
            prepare_next_turn: options.prepare_next_turn.clone(),
            prepare_next_turn_with_context: options.prepare_next_turn_with_context.clone(),
            session_id: options.session_id.clone(),
            thinking_budgets: options.thinking_budgets.clone(),
            transport: options.transport,
            timeout_ms: options.timeout_ms,
            stream_start_timeout_ms: options.stream_start_timeout_ms,
            stream_keep_alive_timeout_ms: options.stream_keep_alive_timeout_ms,
            transport_silence_timeout_ms: options.transport_silence_timeout_ms,
            max_retry_delay_ms: options.max_retry_delay_ms,
            tool_execution: options
                .tool_execution
                .unwrap_or(ToolExecutionMode::Parallel),
            tool_host: options.tool_host.clone(),
            batch_store_factory: options.batch_store_factory.clone(),
            after_tool_freeze: options.after_tool_freeze.clone(),
            execution_scope: options.execution_scope.unwrap_or_else(|| ExecutionScope {
                id: uuid::Uuid::new_v4().to_string(),
                root: String::new(),
            }),
            commit_step: options.commit_step.clone(),
            get_execution_scope: None,
            on_execution_pipeline: options.on_execution_pipeline.clone(),
            removed_tool_hints: options.removed_tool_hints.clone().unwrap_or_default(),
            resolve_unknown_tool_call: options.resolve_unknown_tool_call.clone(),
            abort_server_side_fallback: options.abort_server_side_fallback,
            cursor_exec_handlers: options.cursor_exec_handlers.clone(),
        };

        Self {
            inner: Arc::new(AgentInner {
                internal_channel: options.internal_channel.clone(),
                state: Mutex::new(state),
                listeners: Mutex::new(Listeners {
                    next_id: 0,
                    entries: Vec::new(),
                    unbounded: HashSet::new(),
                }),
                listener_timeout_ms,
                transport_silence_listeners: Mutex::new(TransportSilenceListeners {
                    next_id: 0,
                    entries: Vec::new(),
                }),
                steering_queue: Mutex::new(PendingMessageQueue::new(
                    options.steering_mode.unwrap_or(QueueMode::OneAtATime),
                )),
                follow_up_queue: Mutex::new(PendingMessageQueue::new(
                    options.follow_up_mode.unwrap_or(QueueMode::OneAtATime),
                )),
                active_run: Mutex::new(None),
                last_run_error: Mutex::new(None),
                settings: Mutex::new(settings),
            }),
        }
    }

    /// Subscribe to agent lifecycle events.
    ///
    /// Listener futures are awaited in subscription order, each within `listener_timeout_ms`, and are
    /// included in the current run's settlement. Listeners also receive the active abort signal for the
    /// current run and must stop their own asynchronous work on it.
    ///
    /// `agent_end` is the final emitted event for a run, but the agent does not
    /// become idle until all awaited listeners for that event have settled.
    pub fn subscribe(&self, listener: AgentListener) -> AgentSubscription {
        let mut listeners = lock(&self.inner.listeners);
        let id = listeners.next_id;
        listeners.next_id += 1;
        listeners.entries.push((id, listener));
        AgentSubscription { id }
    }

    /// Subscribe the host's own session listener: awaited in order like any subscriber, but never timed out and
    /// never released by `release_held_listeners`, only by `abandon_run`.
    ///
    /// ADAPTATION: senpi's AgentSession listener is synchronous (it queues its own processing), so the listener
    /// budget never applies to it; the Rust session listener awaits that processing, extension handlers included,
    /// and the extension runner's own handler budgets and release bound it instead.
    pub fn subscribe_unbounded(&self, listener: AgentListener) -> AgentSubscription {
        let subscription = self.subscribe(listener);
        lock(&self.inner.listeners)
            .unbounded
            .insert(subscription.id);
        subscription
    }

    pub fn unsubscribe(&self, subscription: &AgentSubscription) {
        let mut listeners = lock(&self.inner.listeners);
        listeners.entries.retain(|(id, _)| *id != subscription.id);
        listeners.unbounded.remove(&subscription.id);
    }

    /// The provider-wait status of the active request (senpi#4608).
    pub fn on_transport_silence(
        &self,
        listener: OnTransportSilence,
    ) -> TransportSilenceSubscription {
        let mut listeners = lock(&self.inner.transport_silence_listeners);
        let id = listeners.next_id;
        listeners.next_id += 1;
        listeners.entries.push((id, listener));
        TransportSilenceSubscription { id }
    }

    pub fn off_transport_silence(&self, subscription: &TransportSilenceSubscription) {
        lock(&self.inner.transport_silence_listeners)
            .entries
            .retain(|(id, _)| *id != subscription.id);
    }

    /// `listenerTimeoutMs`: the budget each subscriber gets per event.
    pub fn listener_timeout_ms(&self) -> u64 {
        self.inner.listener_timeout_ms
    }

    /// An independent settlement guard must allow each ordered subscriber its own budget.
    pub fn listener_settlement_timeout_ms(&self) -> u64 {
        let subscribers = lock(&self.inner.listeners).entries.len().max(1);
        self.inner
            .listener_timeout_ms
            .saturating_mul(u64::try_from(subscribers).unwrap_or(u64::MAX))
    }

    /// Release subscriber waits held by the current run without retiring their subscriptions; returns how
    /// many were held.
    pub fn release_held_listeners(&self) -> usize {
        lock(&self.inner.active_run)
            .as_ref()
            .map_or(0, |run| run.listeners.release_held())
    }

    /// Current agent state (a snapshot; the TS getter returns the live object).
    pub fn state(&self) -> AgentState {
        lock(&self.inner.state).clone()
    }

    /// `state.messages.length` without cloning the transcript.
    pub fn message_count(&self) -> usize {
        lock(&self.inner.state).messages().len()
    }

    /// Read the newest message without cloning the transcript.
    ///
    /// `state()` clones the whole message list, and the interactive footer asks for context usage on
    /// every frame: cloning there cost 2.6 s of a 6.6 s frame on a 132 MB session. Reading the last
    /// message under the lock keeps that per-frame work proportional to one message.
    pub fn with_last_message<T>(&self, read: impl FnOnce(Option<&AgentMessage>) -> T) -> T {
        let state = lock(&self.inner.state);
        read(state.messages().last())
    }

    /// Read the transcript under the lock without cloning the rest of the state.
    ///
    /// `state()` deep-clones the whole `AgentState`; a reader that needs one message, or only the
    /// message list, borrows it here instead.
    pub fn with_messages<T>(&self, read: impl FnOnce(&[AgentMessage]) -> T) -> T {
        let state = lock(&self.inner.state);
        read(state.messages())
    }

    /// Read the active tool list under the lock without cloning the transcript.
    ///
    /// `state()` deep-clones the whole `AgentState`, hydrated transcript included; tool-only readers
    /// (tool listings rebuilt on every provider request and every eval-card render) borrow it here.
    /// `read` runs under the state lock, so it must not call back into this agent.
    pub fn with_tools<T>(&self, read: impl FnOnce(&[AgentTool]) -> T) -> T {
        let state = lock(&self.inner.state);
        read(state.tools())
    }

    /// Read several state fields from one consistent snapshot without cloning the whole state.
    ///
    /// For a caller that needs more than one field (for example the system prompt, tools and model
    /// of the next turn) and would otherwise deep-clone the transcript through `state()`. `read`
    /// runs under the state lock, so it must not call back into this agent.
    pub fn with_state<T>(&self, read: impl FnOnce(&AgentState) -> T) -> T {
        let state = lock(&self.inner.state);
        read(&state)
    }

    /// `with_messages` plus the transcript's revision, read under the same lock, for a caller that
    /// later commits a derived transcript through `set_messages_if_unchanged`.
    pub fn with_messages_at_revision<T>(&self, read: impl FnOnce(&[AgentMessage], u64) -> T) -> T {
        let state = lock(&self.inner.state);
        read(state.messages(), state.messages_revision())
    }

    /// `state.messages.length > 0` without cloning the transcript.
    pub fn has_messages(&self) -> bool {
        !lock(&self.inner.state).messages().is_empty()
    }

    /// `state.isStreaming || state.pendingToolCalls.size > 0`, read under one lock.
    pub fn is_streaming_or_has_pending_tool_calls(&self) -> bool {
        let state = lock(&self.inner.state);
        state.is_streaming || !state.pending_tool_calls.is_empty()
    }

    /// `state.tools.map(t => t.name)` without cloning the transcript or tool schemas.
    pub fn tool_names(&self) -> Vec<String> {
        lock(&self.inner.state)
            .tools()
            .iter()
            .map(|tool| tool.name().to_owned())
            .collect()
    }

    /// Active tool names plus the named active tool, both from one consistent snapshot.
    pub fn tool_names_and_find(&self, name: &str) -> (Vec<String>, Option<AgentTool>) {
        let state = lock(&self.inner.state);
        let names = state
            .tools()
            .iter()
            .map(|tool| tool.name().to_owned())
            .collect();
        let tool = state
            .tools()
            .iter()
            .find(|candidate| candidate.name() == name)
            .cloned();
        (names, tool)
    }

    /// `state.model` alone, without cloning the transcript and tool list.
    pub fn model(&self) -> Model {
        lock(&self.inner.state).model.clone()
    }

    /// `state.thinkingLevel` alone.
    pub fn thinking_level(&self) -> ModelThinkingLevel {
        lock(&self.inner.state).thinking_level
    }

    /// `state.thinkingSelection` alone.
    pub fn thinking_selection(&self) -> Option<ThinkingSelection> {
        lock(&self.inner.state).thinking_selection.clone()
    }

    /// `state.isStreaming` alone.
    pub fn is_streaming(&self) -> bool {
        lock(&self.inner.state).is_streaming
    }

    /// `state.systemPrompt` alone.
    pub fn system_prompt(&self) -> String {
        lock(&self.inner.state).system_prompt.clone()
    }

    /// `state.systemPromptStablePrefix` alone.
    pub fn system_prompt_stable_prefix(&self) -> Option<String> {
        lock(&self.inner.state).system_prompt_stable_prefix.clone()
    }

    /// Most recent `AgentLoopError` from the last run, if any.
    pub fn last_run_error(&self) -> Option<AgentLoopError> {
        lock(&self.inner.last_run_error).clone()
    }

    pub fn take_last_run_error(&self) -> Option<AgentLoopError> {
        lock(&self.inner.last_run_error).take()
    }

    /// Assign `state.tools`, copying the provided top-level array.
    pub fn set_tools(&self, tools: Vec<AgentTool>) {
        lock(&self.inner.state).set_tools(tools);
    }

    pub fn set_declared_tools(&self, tools: Option<Vec<AgentTool>>) {
        lock(&self.inner.state).declared_tools = tools;
    }

    /// Assign `state.messages`, copying the provided top-level array.
    pub fn set_messages(&self, messages: Vec<AgentMessage>) {
        lock(&self.inner.state).set_messages(messages);
    }

    /// `state.messages.push(...messages)` under one lock: the transcript already held is neither
    /// copied nor replaced, and the revision moves once, exactly as for `set_messages` of the
    /// extended copy.
    pub fn append_messages(&self, messages: Vec<AgentMessage>) {
        lock(&self.inner.state).append_messages(messages);
    }

    /// Assign `state.messages` only when nothing assigned or appended a message since `revision`
    /// (from `with_messages_at_revision`); returns whether it did.
    pub fn set_messages_if_unchanged(&self, revision: u64, messages: Vec<AgentMessage>) -> bool {
        let mut state = lock(&self.inner.state);
        if state.messages_revision() != revision {
            return false;
        }
        state.set_messages(messages);
        true
    }

    pub fn set_system_prompt(&self, system_prompt: impl Into<String>) {
        lock(&self.inner.state).system_prompt = system_prompt.into();
    }

    pub fn set_system_prompt_stable_prefix(&self, prefix: Option<String>) {
        lock(&self.inner.state).system_prompt_stable_prefix = prefix;
    }

    pub fn set_model(&self, model: Model) {
        lock(&self.inner.state).model = model;
    }

    pub fn set_thinking_level(&self, level: ModelThinkingLevel) {
        lock(&self.inner.state).thinking_level = level;
    }

    /// Assign `state.thinkingSelection`.
    pub fn set_thinking_selection(&self, selection: Option<ThinkingSelection>) {
        lock(&self.inner.state).thinking_selection = selection;
    }

    /// `state.reasoningBaseline` alone.
    pub fn reasoning_baseline(&self) -> Option<String> {
        lock(&self.inner.state).reasoning_baseline.clone()
    }

    /// Assign `state.reasoningBaseline`.
    pub fn set_reasoning_baseline(&self, baseline: Option<String>) {
        lock(&self.inner.state).reasoning_baseline = baseline;
    }

    /// `state.reasoningBaseline ??= level`: keep the first pre-update reasoning level.
    pub fn init_reasoning_baseline(&self, level: &str) {
        lock(&self.inner.state)
            .reasoning_baseline
            .get_or_insert_with(|| level.to_owned());
    }

    pub fn steering_mode(&self) -> QueueMode {
        lock(&self.inner.steering_queue).mode
    }

    /// Controls how queued steering messages are drained.
    pub fn set_steering_mode(&self, mode: QueueMode) {
        lock(&self.inner.steering_queue).mode = mode;
    }

    pub fn follow_up_mode(&self) -> QueueMode {
        lock(&self.inner.follow_up_queue).mode
    }

    /// Controls how queued follow-up messages are drained.
    pub fn set_follow_up_mode(&self, mode: QueueMode) {
        lock(&self.inner.follow_up_queue).mode = mode;
    }

    /// Queue a message to be injected after the current assistant turn finishes.
    pub fn steer(&self, message: AgentMessage) {
        lock(&self.inner.steering_queue).enqueue(message);
    }

    /// Queue a message to run only after the agent would otherwise stop.
    pub fn follow_up(&self, message: AgentMessage) {
        lock(&self.inner.follow_up_queue).enqueue(message);
    }

    /// Remove all queued steering messages.
    pub fn clear_steering_queue(&self) {
        lock(&self.inner.steering_queue).clear();
    }

    /// Remove all queued follow-up messages.
    pub fn clear_follow_up_queue(&self) {
        lock(&self.inner.follow_up_queue).clear();
    }

    /// Remove all queued steering and follow-up messages.
    pub fn clear_all_queues(&self) {
        self.clear_steering_queue();
        self.clear_follow_up_queue();
    }

    /// Returns true when either queue still contains pending messages.
    pub fn has_queued_messages(&self) -> bool {
        lock(&self.inner.steering_queue).has_items()
            || lock(&self.inner.follow_up_queue).has_items()
    }

    /// Preview selected messages without consuming them; `all` includes both queues.
    pub fn peek_queued_messages(&self, all: bool) -> Vec<AgentMessage> {
        let mut steering = lock(&self.inner.steering_queue).peek();
        if all {
            steering.extend(lock(&self.inner.follow_up_queue).peek());
        } else if steering.is_empty() {
            return lock(&self.inner.follow_up_queue).peek();
        }
        steering
    }

    /// Every message still waiting in `queue`, in queue order, whatever its drain mode.
    pub fn queued_messages(&self, queue: PendingQueue) -> Vec<AgentMessage> {
        lock(self.pending_queue(queue)).messages.clone()
    }

    /// Returns true when `message` is still waiting in either pending queue.
    pub fn contains_queued_message(&self, message: &AgentMessage) -> bool {
        lock(&self.inner.steering_queue)
            .messages
            .iter()
            .any(|candidate| candidate == message)
            || lock(&self.inner.follow_up_queue)
                .messages
                .iter()
                .any(|candidate| candidate == message)
    }

    /// Remove this exact message from whichever queue holds it; false when it is no longer queued.
    pub fn remove_queued_message(&self, message: &AgentMessage) -> bool {
        lock(&self.inner.steering_queue).remove(message)
            || lock(&self.inner.follow_up_queue).remove(message)
    }

    /// senpi `removeQueuedMessage` / `replaceQueuedMessage`: remove (`next: None`) or replace, keeping its place,
    /// one queued message; false once it was drained into a turn. Replacing a message with itself is a read-only
    /// probe of whether it is still queued.
    ///
    /// ADAPTATION: upstream finds the message object by identity in either queue; Rust messages are values, so
    /// the caller names the queue and which of the equal messages in it it means (`occurrence`, 0-based).
    pub fn change_queued_message(
        &self,
        queue: PendingQueue,
        message: &AgentMessage,
        occurrence: usize,
        next: Option<AgentMessage>,
    ) -> bool {
        lock(self.pending_queue(queue)).change_nth(message, occurrence, next)
    }

    /// Active abort signal for the current run, if any.
    pub fn signal(&self) -> Option<AbortSignal> {
        lock(&self.inner.active_run)
            .as_ref()
            .map(|run| run.abort_controller.signal())
    }

    /// Abort the current run, if one is active.
    pub fn abort(&self, reason: Option<maho_ai::utils::abort::AbortReason>) {
        if let Some(run) = lock(&self.inner.active_run).as_ref() {
            run.abort_controller.abort(reason);
        }
    }

    /// Keep queued steering and follow-up messages for an external owner after
    /// this run reaches agent_end, without changing the active abort signal.
    /// This is ownership suppression for one active run; terminal error/abort
    /// parking is a separate stop-reason policy enforced by the run lifecycle.
    pub fn suppress_queued_message_drain(&self) {
        if let Some(run) = lock(&self.inner.active_run).as_mut() {
            run.suppress_queued_message_drain = true;
        }
    }

    /// Resolve when the current run and all awaited event listeners have finished.
    ///
    /// This resolves after `agent_end` listeners settle.
    pub async fn wait_for_idle(&self) {
        let receiver = lock(&self.inner.active_run)
            .as_ref()
            .map(|run| run.completion.subscribe());
        if let Some(mut receiver) = receiver {
            let _ = receiver.wait_for(|done| *done).await;
        }
    }

    /// Clear transcript state, runtime state, and queued messages.
    pub fn reset(&self) {
        if lock(&self.inner.active_run).is_some() {
            panic!("Agent is already processing. Wait for completion before resetting.");
        }

        {
            let mut state = lock(&self.inner.state);
            state.set_messages(Vec::new());
            state.is_streaming = false;
            state.streaming_message = None;
            state.pending_tool_calls.clear();
            state.error_message = None;
            state.provider_diagnostic = None;
        }
        *lock(&self.inner.last_run_error) = None;
        self.clear_follow_up_queue();
        self.clear_steering_queue();
    }

    /// Start a new prompt from text, a single message, or a batch of messages.
    pub async fn prompt(&self, input: AgentPromptInput) {
        if lock(&self.inner.active_run).is_some() {
            panic!(
                "Agent is already processing a prompt. Use steer() or followUp() to queue messages, or wait for completion."
            );
        }
        let messages = self.normalize_prompt_input(input);
        crate::heap_future::heap_future(|| {
            self.run_prompt_messages(messages, PromptRunOptions::default())
        })
        .await;
    }

    /// Continue by delivering queued input first when a compaction leaves custom context at the tail.
    /// Queue-first recovery takes precedence over `deferQueuedMessages`: the selected queued message is
    /// the continuation input, while timeout overrides still apply to its first provider request.
    pub async fn continue_with_queued_messages(
        &self,
        options: AgentContinuationOptions,
    ) -> Result<(), AgentContinueError> {
        if lock(&self.inner.active_run).is_some() {
            return Err(AgentContinueError::AlreadyProcessing);
        }

        let last_role = lock(&self.inner.state)
            .messages()
            .last()
            .map(|message| message.role().to_owned());
        if last_role.as_deref() == Some("assistant") {
            return self.continue_run(options).await;
        }

        if lock(&self.inner.steering_queue).has_items() {
            self.run_queued_messages(
                PendingQueue::Steering,
                PromptRunOptions {
                    skip_initial_steering_poll: true,
                    initial_request_timeout_ms: options.timeout_ms,
                    initial_request_stream_start_timeout_ms: options.stream_start_timeout_ms,
                },
            )
            .await?;
            return Ok(());
        }

        if lock(&self.inner.follow_up_queue).has_items() {
            self.run_queued_messages(
                PendingQueue::FollowUp,
                PromptRunOptions {
                    skip_initial_steering_poll: false,
                    initial_request_timeout_ms: options.timeout_ms,
                    initial_request_stream_start_timeout_ms: options.stream_start_timeout_ms,
                },
            )
            .await?;
            return Ok(());
        }

        self.continue_run(options).await
    }

    /// Continue from the current transcript. The last message must be a user or tool-result message.
    /// Queue deferral and timeout overrides apply only to the first provider request; later requests in
    /// the same run and later runs use the configured Agent defaults.
    pub async fn continue_run(
        &self,
        options: AgentContinuationOptions,
    ) -> Result<(), AgentContinueError> {
        if lock(&self.inner.active_run).is_some() {
            return Err(AgentContinueError::AlreadyProcessing);
        }

        let last_message = lock(&self.inner.state).messages().last().cloned();
        let Some(last_message) = last_message else {
            return Err(AgentContinueError::NoMessages);
        };

        if last_message.role() == "assistant" {
            if lock(&self.inner.steering_queue).has_items() {
                self.run_queued_messages(
                    PendingQueue::Steering,
                    PromptRunOptions {
                        skip_initial_steering_poll: true,
                        initial_request_timeout_ms: options.timeout_ms,
                        initial_request_stream_start_timeout_ms: options.stream_start_timeout_ms,
                    },
                )
                .await?;
                return Ok(());
            }

            if lock(&self.inner.follow_up_queue).has_items() {
                self.run_queued_messages(
                    PendingQueue::FollowUp,
                    PromptRunOptions {
                        skip_initial_steering_poll: false,
                        initial_request_timeout_ms: options.timeout_ms,
                        initial_request_stream_start_timeout_ms: options.stream_start_timeout_ms,
                    },
                )
                .await?;
                return Ok(());
            }

            return Err(AgentContinueError::AssistantTail);
        }

        crate::heap_future::heap_future(|| self.run_continuation(options)).await
    }

    /// Explicit extension boundary continuation, including an assistant-only transcript tail.
    pub async fn continue_boundary(&self) -> Result<(), AgentContinueError> {
        if lock(&self.inner.active_run).is_some() {
            return Err(AgentContinueError::AlreadyProcessing);
        }
        if !self.has_messages() {
            return Err(AgentContinueError::NoMessages);
        }
        self.run_with_lifecycle(|signal| async move {
            Box::pin(run_agent_loop(
                Vec::new(),
                self.create_context_snapshot(),
                self.create_loop_config(PromptRunOptions::default()),
                run_event_sink(self.clone(), signal.clone()),
                signal,
                Some(self.stream_function()),
            ))
            .await
            .map(|_| ())
        })
        .await
    }

    fn normalize_prompt_input(&self, input: AgentPromptInput) -> Vec<AgentMessage> {
        match input {
            AgentPromptInput::Messages(messages) => messages,
            AgentPromptInput::Message(message) => vec![message],
            AgentPromptInput::Text { text, images } => {
                let mut content = vec![ContentBlock::text(text)];
                content.extend(images.into_iter().map(ContentBlock::Image));
                vec![AgentMessage::Llm(Message::User(UserMessage {
                    details: None,
                    content: UserContent::Blocks(content),
                    timestamp: now_ms(),
                }))]
            }
        }
    }

    async fn run_prompt_messages(&self, messages: Vec<AgentMessage>, options: PromptRunOptions) {
        self.run_with_lifecycle(|signal| {
            let messages = messages.clone();
            async move {
                let context = self.create_context_snapshot();
                let config = self.create_loop_config(options);
                crate::heap_future::heap_future(|| {
                    run_agent_loop(
                        messages,
                        context,
                        config,
                        run_event_sink(self.clone(), signal.clone()),
                        signal,
                        Some(self.stream_function()),
                    )
                })
                .await
                .map(|_| ())
            }
        })
        .await
        .unwrap_or_else(|_| panic!("Agent is already processing."));
    }

    async fn run_queued_messages(
        &self,
        queue: PendingQueue,
        options: PromptRunOptions,
    ) -> Result<(), AgentContinueError> {
        self.run_with_lifecycle(|signal| async move {
            Box::pin(self.run_claimed_queue(queue, options, signal)).await
        })
        .await
    }

    async fn run_claimed_queue(
        &self,
        queue: PendingQueue,
        options: PromptRunOptions,
        signal: Option<AbortSignal>,
    ) -> Result<(), AgentLoopError> {
        let config = self.create_loop_config(options);
        let messages = match self.take_queued_messages(queue).await {
            Ok(messages) => messages,
            Err(error) => {
                crate::agent_loop::emit_run_failure(
                    &config,
                    error.0,
                    true,
                    &run_event_sink(self.clone(), signal.clone()),
                )
                .await;
                return Ok(());
            }
        };
        if messages.is_empty() {
            return Ok(());
        }
        Box::pin(run_agent_loop(
            messages,
            self.create_context_snapshot(),
            config,
            run_event_sink(self.clone(), signal.clone()),
            signal,
            Some(self.stream_function()),
        ))
        .await
        .map(|_| ())
    }

    async fn run_continuation(
        &self,
        options: AgentContinuationOptions,
    ) -> Result<(), AgentContinueError> {
        self.run_with_lifecycle(|signal| async move {
            let context = self.create_context_snapshot();
            let config = self.create_loop_config(PromptRunOptions {
                skip_initial_steering_poll: options.defer_queued_messages == Some(true),
                initial_request_timeout_ms: options.timeout_ms,
                initial_request_stream_start_timeout_ms: options.stream_start_timeout_ms,
            });
            crate::heap_future::heap_future(|| {
                run_agent_loop_continue(
                    context,
                    config,
                    run_event_sink(self.clone(), signal.clone()),
                    signal,
                    Some(self.stream_function()),
                )
            })
            .await
            .map(|_| ())
        })
        .await
    }

    fn create_context_snapshot(&self) -> AgentContext {
        let state = lock(&self.inner.state);
        AgentContext {
            system_prompt: state.system_prompt.clone(),
            system_prompt_stable_prefix: state.system_prompt_stable_prefix.clone(),
            messages: state.messages().to_vec(),
            tools: Some(state.tools().to_vec()),
            declared_tools: state.declared_tools.clone(),
        }
    }

    fn create_loop_config(&self, options: PromptRunOptions) -> AgentLoopConfig {
        // Read before the settings and state locks: events of this run's loop are accepted only while it is active.
        let run_signal = self.signal();
        let settings = lock(&self.inner.settings);
        let state = lock(&self.inner.state);

        let reasoning = match state.reasoning_baseline.as_deref() {
            Some(baseline) => parse_thinking_level(baseline),
            None => model_thinking_level_to_reasoning(state.thinking_level),
        };

        let mut config = AgentLoopConfig::new(state.model.clone(), settings.convert_to_llm.clone());
        // A run gets a progress sink only if an internal listener exists at run start.
        config.internal_progress_sink =
            crate::internal_events::internal_loop_sink(self.inner.internal_channel.as_ref());
        if config.internal_progress_sink.is_some() {
            let agent = self.clone();
            config.captured_event_sink = Some(Arc::new(move |event| {
                let agent = agent.clone();
                let run_signal = run_signal.clone();
                Box::pin(async move { agent.emit_run_event(event, run_signal.as_ref()).await })
            }));
        }
        config.options = SimpleStreamOptions {
            stream: maho_ai::types::StreamOptions {
                request: ProviderRequestOptions {
                    timeout_ms: settings.timeout_ms,
                    max_retry_delay_ms: settings.max_retry_delay_ms,
                    on_payload: settings.on_payload.clone(),
                    on_response: settings.on_response.clone(),
                    abort_server_side_fallback: settings.abort_server_side_fallback,
                    ..ProviderRequestOptions::default()
                },
                session_id: settings.session_id.clone(),
                transport: settings.transport,
                ..maho_ai::types::StreamOptions::default()
            },
            reasoning,
            thinking_selection: state.thinking_selection.clone(),
            thinking_budgets: settings.thinking_budgets.clone(),
            ..SimpleStreamOptions::default()
        };
        config.transform_context = settings.transform_context.clone();
        config.get_api_key = settings.get_api_key.clone();
        config.stream_start_timeout_ms = settings.stream_start_timeout_ms;
        config.stream_keep_alive_timeout_ms = settings.stream_keep_alive_timeout_ms;
        config.transport_silence_timeout_ms = settings.transport_silence_timeout_ms;
        let silence_agent = self.clone();
        config.on_transport_silence = Some(Arc::new(move |status: TransportSilenceStatus| {
            let listeners: Vec<OnTransportSilence> =
                lock(&silence_agent.inner.transport_silence_listeners)
                    .entries
                    .iter()
                    .map(|(_, listener)| Arc::clone(listener))
                    .collect();
            for listener in listeners {
                listener(status);
            }
        }));
        config.initial_request_timeout_ms = options.initial_request_timeout_ms;
        config.initial_request_stream_start_timeout_ms =
            options.initial_request_stream_start_timeout_ms;
        config.tool_execution = Some(settings.tool_execution);
        config.tool_host = settings.tool_host.clone();
        config.batch_store_factory = settings.batch_store_factory.clone();
        config.after_tool_freeze = settings.after_tool_freeze.clone();
        config.execution_scope = Some(match &settings.get_execution_scope {
            Some(get_scope) => get_scope(),
            None => settings.execution_scope.clone(),
        });
        config.commit_step = settings.commit_step.clone();
        config.on_execution_pipeline = settings.on_execution_pipeline.clone();
        config.removed_tool_hints = Some(settings.removed_tool_hints.clone());
        config.resolve_unknown_tool_call = settings.resolve_unknown_tool_call.clone();
        config.before_tool_call = settings.before_tool_call.clone();
        config.after_tool_call = settings.after_tool_call.clone();
        config.cursor_exec_handlers = settings.cursor_exec_handlers.clone();
        // `{ action: "end" }` ends the run without polling queues, so the fork's post-run queue drain is
        // suppressed for this run as well: queued input stays for its owner.
        config.finish_turn = settings.finish_turn.clone().map(|finish_turn| {
            let agent = self.clone();
            let wrapped: crate::types::FinishTurn = Arc::new(move |context, signal| {
                let agent = agent.clone();
                let finish_turn = finish_turn.clone();
                Box::pin(async move {
                    let decision = finish_turn(context, signal).await;
                    if decision == Some(crate::types::AgentTurnDecision::End) {
                        agent.suppress_queued_message_drain();
                    }
                    decision
                })
            });
            wrapped
        });
        config.prepare_request = settings.prepare_request.clone();

        if let Some(should_stop_after_turn) = settings.should_stop_after_turn.clone() {
            let agent = self.clone();
            config.should_stop_after_turn = Some(Arc::new(move |context| {
                let signal = agent.signal();
                should_stop_after_turn(context, signal)
            }));
        }

        if settings.prepare_next_turn_with_context.is_some() || settings.prepare_next_turn.is_some()
        {
            let agent = self.clone();
            let with_context = settings.prepare_next_turn_with_context.clone();
            let without_context = settings.prepare_next_turn.clone();
            config.prepare_next_turn = Some(Arc::new(move |context| {
                let signal = agent.signal();
                if let Some(with_context) = with_context.clone() {
                    return with_context(context, signal);
                }
                match without_context.clone() {
                    Some(without_context) => without_context(signal),
                    None => Box::pin(async { None }),
                }
            }));
        }

        let skip_initial_steering_poll =
            Arc::new(AtomicBool::new(options.skip_initial_steering_poll));
        let steering_generation = Arc::new(Mutex::new(
            lock(&self.inner.steering_queue).clear_generation(),
        ));
        let follow_up_generation = Arc::new(Mutex::new(
            lock(&self.inner.follow_up_queue).clear_generation(),
        ));
        let steering_generation_for_restore = steering_generation.clone();
        let follow_up_generation_for_restore = follow_up_generation.clone();

        let port = settings.queued_input_port.clone();
        let steering_port = port.clone();
        let steering_agent = self.clone();
        config.get_steering_messages = Some(Arc::new(move || {
            if skip_initial_steering_poll.swap(false, Ordering::SeqCst) {
                return Box::pin(async { Vec::new() });
            }
            let agent = steering_agent.clone();
            let generation = steering_generation.clone();
            let drain: QueuedDrain = Arc::new(move || {
                let mut queue = lock(&agent.inner.steering_queue);
                *lock(&generation) = queue.clear_generation();
                queue.drain()
            });
            match &steering_port {
                Some(port) => port.claim(PendingQueue::Steering, drain),
                None => {
                    let messages = drain();
                    Box::pin(async move { messages })
                }
            }
        }));

        let follow_up_port = port.clone();
        let follow_up_agent = self.clone();
        config.get_follow_up_messages = Some(Arc::new(move || {
            let agent = follow_up_agent.clone();
            let generation = follow_up_generation.clone();
            let drain: QueuedDrain = Arc::new(move || {
                let mut queue = lock(&agent.inner.follow_up_queue);
                *lock(&generation) = queue.clear_generation();
                queue.drain()
            });
            match &follow_up_port {
                Some(port) => port.claim(PendingQueue::FollowUp, drain),
                None => {
                    let messages = drain();
                    Box::pin(async move { messages })
                }
            }
        }));

        if let Some(port) = port.clone() {
            config.commit_queued_consumption = Some(Arc::new(move |queue, messages| {
                port.commit_consumption(queue, messages)
            }));
        }

        let restore_agent = self.clone();
        config.restore_pending_messages = Some(Arc::new(move |queue, messages| {
            let generation = match queue {
                PendingQueue::Steering => *lock(&steering_generation_for_restore),
                PendingQueue::FollowUp => *lock(&follow_up_generation_for_restore),
            };
            let give_back = restore_agent.give_back(queue, messages.clone(), generation);
            match &port {
                Some(port) => port.release(queue, messages, give_back),
                None => {
                    (give_back.restore)();
                    Box::pin(async {})
                }
            }
        }));

        config
    }

    fn pending_queue(&self, queue: PendingQueue) -> &Mutex<PendingMessageQueue> {
        match queue {
            PendingQueue::Steering => &self.inner.steering_queue,
            PendingQueue::FollowUp => &self.inner.follow_up_queue,
        }
    }

    fn give_back(
        &self,
        queue: PendingQueue,
        messages: Vec<AgentMessage>,
        generation: u64,
    ) -> QueuedGiveBack {
        let check_agent = self.clone();
        let restore_agent = self.clone();
        QueuedGiveBack {
            restorable: Arc::new(move || {
                lock(check_agent.pending_queue(queue)).clear_generation() == generation
            }),
            restore: Arc::new(move || {
                let mut pending = lock(restore_agent.pending_queue(queue));
                if pending.clear_generation() != generation {
                    return false;
                }
                pending.prepend(messages.clone());
                true
            }),
        }
    }

    async fn take_queued_messages(
        &self,
        queue: PendingQueue,
    ) -> Result<Vec<AgentMessage>, crate::local_failure::LocalFailure> {
        let port = lock(&self.inner.settings)
            .queued_input_port
            .clone()
            .map(crate::local_failure::local_failure_port);
        let Some(port) = port else {
            return Ok(lock(self.pending_queue(queue)).drain());
        };
        let generation = Arc::new(Mutex::new(
            lock(self.pending_queue(queue)).clear_generation(),
        ));
        let drain_generation = generation.clone();
        let agent = self.clone();
        let messages = port
            .claim(
                queue,
                Arc::new(move || {
                    let mut pending = lock(agent.pending_queue(queue));
                    *lock(&drain_generation) = pending.clear_generation();
                    pending.drain()
                }),
            )
            .await;
        if !messages.is_empty()
            && let Err(error) = port.commit_local(queue, messages.clone()).await
        {
            let claimed_generation = *lock(&generation);
            port.release(
                queue,
                messages.clone(),
                self.give_back(queue, messages, claimed_generation),
            )
            .await;
            return Err(error);
        }
        Ok(messages)
    }

    pub fn set_finish_turn(&self, callback: Option<crate::types::FinishTurn>) {
        lock(&self.inner.settings).finish_turn = callback;
    }

    pub fn set_prepare_request(&self, callback: Option<crate::types::PrepareRequest>) {
        lock(&self.inner.settings).prepare_request = callback;
    }

    pub fn set_queued_input_port(&self, port: Option<Arc<dyn QueuedInputPort>>) {
        lock(&self.inner.settings).queued_input_port = port;
    }

    async fn run_with_lifecycle<F, Fut>(&self, executor: F) -> Result<(), AgentContinueError>
    where
        F: FnOnce(Option<AbortSignal>) -> Fut,
        Fut: std::future::Future<Output = Result<(), AgentLoopError>>,
    {
        let abort_controller = AbortController::new();
        {
            let mut slot = lock(&self.inner.active_run);
            if slot.is_some() {
                return Err(AgentContinueError::AlreadyProcessing);
            }
            let (completion, _) = tokio::sync::watch::channel(false);
            *slot = Some(ActiveRun {
                completion,
                abort_controller: abort_controller.clone(),
                suppress_queued_message_drain: false,
                listeners: Arc::new(RunListeners::default()),
            });
        }
        let mut guard = RunGuard {
            agent: self,
            controller: &abort_controller,
            finished: false,
        };
        *lock(&self.inner.last_run_error) = None;

        {
            let mut state = lock(&self.inner.state);
            state.is_streaming = true;
            state.streaming_message = None;
            state.error_message = None;
            state.provider_diagnostic = None;
        }

        let run_signal = abort_controller.signal();
        let outcome = crate::heap_future::heap_future(|| executor(Some(run_signal.clone()))).await;

        // An abandoned run already emitted its terminal events and freed the agent (senpi#8804).
        if !self.is_active_run(&run_signal) {
            guard.finished = true;
            return Ok(());
        }
        if self.settle_listener_failure().await {
            guard.finished = true;
            return Ok(());
        }

        if let Err(err) = outcome {
            *lock(&self.inner.last_run_error) = Some(err.clone());
            self.handle_run_failure(err, abort_controller.signal().aborted(), false)
                .await;
            guard.finished = true;
            return Ok(());
        }

        // A provider-returned terminal error/abort has no safe implicit owner for
        // queued work. Park it until an external retry/compaction owner continues,
        // or until a later admitted prompt drains it through the normal queue poll.
        loop {
            let run_continues = {
                let active_run = lock(&self.inner.active_run);
                match active_run.as_ref() {
                    Some(run) => {
                        !abort_controller.signal().aborted() && !run.suppress_queued_message_drain
                    }
                    None => false,
                }
            };
            if !run_continues
                || !self.can_drain_queued_messages_after_run()
                || !self.has_queued_messages()
            {
                break;
            }
            let drained = self
                .run_queued_messages_after_agent_end(Some(abort_controller.signal()))
                .await;
            if !self.is_active_run(&run_signal) {
                guard.finished = true;
                return Ok(());
            }
            if self.settle_listener_failure().await {
                break;
            }
            if let Err(err) = drained {
                *lock(&self.inner.last_run_error) = Some(err.clone());
                self.handle_run_failure(err, abort_controller.signal().aborted(), false)
                    .await;
                break;
            }
        }

        guard.finished = true;
        Ok(())
    }

    /// Terminalize a run its abort could not end (senpi#8804): something the loop awaits ignores the abort signal,
    /// so the run would otherwise hold the agent forever. The aborted terminal events go out under a fresh run
    /// context, then the agent is free; any later event the abandoned loop emits is dropped, and queued input
    /// stays queued. Returns false when no run is active.
    pub async fn abandon_run(&self, reason: AbortReason) -> bool {
        let terminal_controller = AbortController::new();
        let (abandoned_controller, abandoned_listeners) = {
            let mut slot = lock(&self.inner.active_run);
            let Some(abandoned) = slot.take() else {
                return false;
            };
            *slot = Some(ActiveRun {
                completion: abandoned.completion,
                abort_controller: terminal_controller.clone(),
                suppress_queued_message_drain: true,
                listeners: Arc::new(RunListeners::default()),
            });
            (abandoned.abort_controller, abandoned.listeners)
        };
        if !abandoned_controller.signal().aborted() {
            abandoned_controller.abort(Some(reason.clone()));
        }
        abandoned_listeners.release_all();
        self.handle_run_failure_with(AgentStreamError::from_abort_reason(reason), true, None)
            .await;
        self.finish_run_if_active(&terminal_controller.signal());
        true
    }

    fn is_active_run(&self, run_signal: &AbortSignal) -> bool {
        lock(&self.inner.active_run)
            .as_ref()
            .is_some_and(|run| run.abort_controller.signal().same_signal(run_signal))
    }

    /// A subscriber that outlived its budget ends the run as a local failure, not a provider failure (senpi#4054).
    async fn settle_listener_failure(&self) -> bool {
        let failure = lock(&self.inner.active_run)
            .as_ref()
            .and_then(|run| lock(&run.listeners.failure).clone());
        let Some(message) = failure else {
            return false;
        };
        let error = AgentLoopError::Other(message);
        *lock(&self.inner.last_run_error) = Some(error.clone());
        self.handle_run_failure(error, false, true).await;
        true
    }

    async fn handle_run_failure(&self, error: AgentLoopError, aborted: bool, local: bool) {
        let failure_source = (!aborted
            && (local || crate::local_failure::is_local_failure(&error)))
        .then_some(maho_ai::types::AssistantFailureSource::Local);
        self.handle_run_failure_with(
            AgentStreamError::Other {
                message: error.to_string(),
            },
            aborted,
            failure_source,
        )
        .await;
    }

    /// The terminal failure message keeps the abort source its error owns (senpi
    /// `ownedAbortSource(error)`): a provider retry watchdog or a compaction (senpi#4172).
    async fn handle_run_failure_with(
        &self,
        error: AgentStreamError,
        aborted: bool,
        failure_source: Option<maho_ai::types::AssistantFailureSource>,
    ) {
        let model = self.model();
        let stop_reason = if aborted {
            maho_ai::types::StopReason::Aborted
        } else {
            maho_ai::types::StopReason::Error
        };
        let mut failure_message =
            create_terminal_failure_assistant_message(&model, stop_reason, &error, None);
        failure_message.failure_source = failure_source;
        let failure = AgentMessage::Llm(Message::Assistant(Arc::new(failure_message)));
        self.process_events(AgentEvent::MessageStart {
            message: failure.clone(),
            streaming: None,
        })
        .await;
        self.process_events(AgentEvent::MessageEnd {
            message: failure.clone(),
        })
        .await;
        self.process_events(AgentEvent::TurnEnd {
            message: failure.clone(),
            tool_results: Vec::new(),
        })
        .await;
        self.process_events(AgentEvent::AgentEnd {
            messages: vec![failure],
        })
        .await;
    }

    fn can_drain_queued_messages_after_run(&self) -> bool {
        let state = lock(&self.inner.state);
        let Some(last_message) = state.messages().last() else {
            return true;
        };
        match last_message.as_assistant() {
            Some(assistant) => {
                assistant.stop_reason != maho_ai::types::StopReason::Error
                    && assistant.stop_reason != maho_ai::types::StopReason::Aborted
            }
            None => true,
        }
    }

    async fn run_queued_messages_after_agent_end(
        &self,
        signal: Option<AbortSignal>,
    ) -> Result<(), AgentLoopError> {
        if lock(&self.inner.steering_queue).has_items() {
            return self
                .run_claimed_queue(
                    PendingQueue::Steering,
                    PromptRunOptions {
                        skip_initial_steering_poll: true,
                        initial_request_timeout_ms: None,
                        initial_request_stream_start_timeout_ms: None,
                    },
                    signal,
                )
                .await;
        }
        if lock(&self.inner.follow_up_queue).has_items() {
            return self
                .run_claimed_queue(PendingQueue::FollowUp, PromptRunOptions::default(), signal)
                .await;
        }
        Ok(())
    }

    /// `finishRun`, only for the run that is still the active one: an abandoned run's late settlement must not end
    /// the run that replaced it.
    fn finish_run_if_active(&self, run_signal: &AbortSignal) {
        let mut state = lock(&self.inner.state);
        let mut active_run = lock(&self.inner.active_run);
        let Some(run) = active_run.as_ref() else {
            return;
        };
        if !run.abort_controller.signal().same_signal(run_signal) {
            return;
        }
        state.is_streaming = false;
        state.streaming_message = None;
        state.pending_tool_calls.clear();
        let _ = run.completion.send(true);
        *active_run = None;
    }

    /// Reduce internal state for a loop event, then await listeners.
    ///
    /// `agent_end` only means no further loop events will be emitted. The run is
    /// considered idle later, after all awaited listeners for `agent_end` finish
    /// and `finishRun()` clears runtime-owned state.
    async fn process_events(&self, event: AgentEvent) {
        self.process_captured_events(maho_ai::utils::assistant_capture::Captured::bare(event))
            .await;
    }

    /// `processEvents` for an event that may carry its assistant capture; only the internal
    /// channel sees the capture, public listeners get the bare event.
    async fn process_captured_events(
        &self,
        captured: maho_ai::utils::assistant_capture::Captured<AgentEvent>,
    ) {
        let run = {
            let mut state = lock(&self.inner.state);
            reduce_event(&mut state, &captured.value);
            lock(&self.inner.active_run)
                .as_ref()
                .map(|run| (run.abort_controller.clone(), Arc::clone(&run.listeners)))
        };
        let Some((controller, run_listeners)) = run else {
            // TS throws "Agent listener invoked outside active run"; the Rust event sink has no
            // error channel, and no loop event is ever emitted outside a run.
            return;
        };
        self.dispatch_run_event(captured, &controller, &run_listeners)
            .await;
    }

    /// The listener half of `processEvents`, for the run `controller` and `run_listeners` belong to.
    async fn dispatch_run_event(
        &self,
        captured: maho_ai::utils::assistant_capture::Captured<AgentEvent>,
        controller: &AbortController,
        run_listeners: &RunListeners,
    ) {
        let event = captured.value.clone();
        if let Some(internal) = crate::internal_events::dispatch_internal_agent(
            self.inner.internal_channel.as_ref(),
            crate::internal_events::InternalEvent::Event(Box::new(captured)),
        ) {
            internal.await;
        }
        let listeners: Vec<(u64, AgentListener, bool)> = {
            let listeners = lock(&self.inner.listeners);
            listeners
                .entries
                .iter()
                .map(|(id, listener)| (*id, listener.clone(), !listeners.unbounded.contains(id)))
                .collect()
        };
        let last = listeners.len().saturating_sub(1);
        let mut owned = Some(event);
        for (index, (id, listener, bounded)) in listeners.iter().enumerate() {
            let next = if index == last {
                owned.take()
            } else {
                owned.clone()
            };
            if let Some(next) = next
                && !self
                    .await_listener(*id, listener, *bounded, next, controller, run_listeners)
                    .await
            {
                return;
            }
        }
    }

    /// `awaitListener` (senpi#4054): one subscriber, within `listener_timeout_ms`. A released wait retires the
    /// subscriber for this run; a timeout also fails the run locally and stops this event's remaining subscribers.
    /// Either way the subscriber's own future keeps running detached, as the abandoned promise does in senpi.
    ///
    /// ADAPTATION: senpi also releases every held wait when the run's signal aborts. Rust listeners always return a
    /// future, so that would retire every async subscriber (the session's included) on each abort and drop the
    /// aborted run's terminal events for it; here a held wait is released only by `release_held_listeners` or
    /// `abandon_run`, and the budget bounds it otherwise. An unbounded subscriber (`subscribe_unbounded`) has no
    /// budget and is released only by `abandon_run`.
    async fn await_listener(
        &self,
        id: u64,
        listener: &AgentListener,
        bounded: bool,
        event: AgentEvent,
        controller: &AbortController,
        run: &RunListeners,
    ) -> bool {
        // An abandoned run's loop stops reaching subscribers mid-event (senpi#8804).
        if !self.is_active_run(&controller.signal()) {
            return false;
        }
        if lock(&run.retired).contains(&id) {
            return true;
        }
        let event_type = agent_event_type(&event);
        let timeout_ms = self.inner.listener_timeout_ms;
        let mut pending = listener(event, controller.signal());
        if !bounded {
            let abandoned = run.abandon.notified();
            tokio::pin!(abandoned);
            tokio::select! {
                biased;
                () = &mut pending => {}
                () = &mut abandoned => maho_ai::wasm_rt::spawn_detached(pending),
            }
            return true;
        }
        run.held.fetch_add(1, Ordering::SeqCst);
        let released = run.release.notified();
        tokio::pin!(released);
        let outcome = tokio::select! {
            biased;
            () = &mut pending => ListenerWait::Done,
            () = &mut released => ListenerWait::Released,
            () = maho_ai::wasm_rt::sleep(Duration::from_millis(timeout_ms)) => ListenerWait::TimedOut,
        };
        run.held.fetch_sub(1, Ordering::SeqCst);
        if matches!(outcome, ListenerWait::Done) {
            return true;
        }
        lock(&run.retired).insert(id);
        maho_ai::wasm_rt::spawn_detached(pending);
        if matches!(outcome, ListenerWait::Released) {
            return true;
        }
        let name = format!("subscriber #{}", id + 1);
        let message =
            format!("Agent subscriber {name} timed out during {event_type} after {timeout_ms}ms");
        tracing::warn!(
            listener = %name,
            event = event_type,
            timeout_ms,
            "Agent subscriber timeout"
        );
        *lock(&run.failure) = Some(message.clone());
        controller.abort(Some(AbortReason::new(
            AGENT_LISTENER_TIMEOUT_ERROR_NAME,
            message,
        )));
        false
    }

    /// `emitRunEvent`: a loop event reaches listeners only while its own run is the active one and no subscriber
    /// has failed it, so an abandoned loop's late events are dropped (senpi#8804). The check, the state reduction
    /// and the capture of the run's listener context happen under one lock pair, so an abandon cannot slip between.
    async fn emit_run_event(
        &self,
        captured: maho_ai::utils::assistant_capture::Captured<AgentEvent>,
        run_signal: Option<&AbortSignal>,
    ) {
        let Some(run_signal) = run_signal else {
            self.process_captured_events(captured).await;
            return;
        };
        let run = {
            let mut state = lock(&self.inner.state);
            let active_run = lock(&self.inner.active_run);
            let Some(run) = active_run.as_ref().filter(|run| {
                run.abort_controller.signal().same_signal(run_signal)
                    && lock(&run.listeners.failure).is_none()
            }) else {
                return;
            };
            reduce_event(&mut state, &captured.value);
            (run.abort_controller.clone(), Arc::clone(&run.listeners))
        };
        self.dispatch_run_event(captured, &run.0, &run.1).await;
    }

    /// Emit a host-generated event through the normal listener pipeline.
    ///
    /// Used by the Cursor exec bridge: bridge-run tools execute inside the
    /// provider stream, outside the loop's executor, so their
    /// `tool_execution_start`/`tool_execution_end` lifecycle must be injected
    /// here or the live tool card for a synthesized call never resolves.
    /// A bridge execution may settle after an aborted run has already ended; its
    /// late lifecycle event belongs to that finished run and must be discarded.
    pub async fn emit_external_event(&self, event: AgentEvent, run_signal: Option<AbortSignal>) {
        let Some(run_signal) = run_signal.or_else(|| self.signal()) else {
            return;
        };
        self.emit_run_event(
            maho_ai::utils::assistant_capture::Captured::bare(event),
            Some(&run_signal),
        )
        .await;
    }

    pub async fn build_provider_context(
        &self,
        context: &AgentContext,
        signal: Option<AbortSignal>,
    ) -> maho_ai::types::Context {
        let config = self.create_loop_config(PromptRunOptions::default());
        build_provider_context(context, &config, signal.as_ref()).await
    }

    /// `Agent.streamFunction`.
    pub fn stream_function(&self) -> StreamFn {
        lock(&self.inner.settings).stream_function.clone()
    }

    /// `Agent.streamFunction` (public mutable field in TS).
    pub fn set_stream_function(&self, stream_fn: StreamFn) {
        lock(&self.inner.settings).stream_function = stream_fn;
    }

    /// `Agent.convertToLlm`.
    pub fn set_convert_to_llm(&self, convert_to_llm: ConvertToLlm) {
        lock(&self.inner.settings).convert_to_llm = convert_to_llm;
    }

    /// `Agent.convertToLlm` (read side of the public TS field).
    pub fn convert_to_llm(&self) -> ConvertToLlm {
        lock(&self.inner.settings).convert_to_llm.clone()
    }

    /// `Agent.transformContext` (read side of the public TS field).
    pub fn transform_context(&self) -> Option<TransformContext> {
        lock(&self.inner.settings).transform_context.clone()
    }

    /// `Agent.onPayload` (read side of the public TS field).
    pub fn on_payload(&self) -> Option<OnPayload> {
        lock(&self.inner.settings).on_payload.clone()
    }

    /// `Agent.onResponse` (read side of the public TS field).
    pub fn on_response(&self) -> Option<OnResponse> {
        lock(&self.inner.settings).on_response.clone()
    }

    /// `Agent.transformContext`.
    pub fn set_transform_context(&self, transform_context: Option<TransformContext>) {
        lock(&self.inner.settings).transform_context = transform_context;
    }

    /// `Agent.getApiKey`.
    pub fn set_get_api_key(&self, get_api_key: Option<GetApiKey>) {
        lock(&self.inner.settings).get_api_key = get_api_key;
    }

    /// `Agent.beforeToolCall`.
    pub fn set_before_tool_call(&self, before_tool_call: Option<BeforeToolCall>) {
        lock(&self.inner.settings).before_tool_call = before_tool_call;
    }

    /// `Agent.afterToolCall`.
    pub fn set_after_tool_call(&self, after_tool_call: Option<AfterToolCall>) {
        lock(&self.inner.settings).after_tool_call = after_tool_call;
    }

    /// `Agent.shouldStopAfterTurn`.
    pub fn set_should_stop_after_turn(&self, callback: Option<ShouldStopAfterTurnWithSignal>) {
        lock(&self.inner.settings).should_stop_after_turn = callback;
    }

    /// `Agent.prepareNextTurn` (getter).
    pub fn prepare_next_turn(&self) -> Option<PrepareNextTurnWithoutContext> {
        lock(&self.inner.settings).prepare_next_turn.clone()
    }

    /// `Agent.prepareNextTurnWithContext` (getter).
    pub fn prepare_next_turn_with_context(&self) -> Option<PrepareNextTurnWithContext> {
        lock(&self.inner.settings)
            .prepare_next_turn_with_context
            .clone()
    }

    /// `Agent.prepareNextTurn`.
    pub fn set_prepare_next_turn(&self, callback: Option<PrepareNextTurnWithoutContext>) {
        lock(&self.inner.settings).prepare_next_turn = callback;
    }

    /// `Agent.prepareNextTurnWithContext`.
    pub fn set_prepare_next_turn_with_context(&self, callback: Option<PrepareNextTurnWithContext>) {
        lock(&self.inner.settings).prepare_next_turn_with_context = callback;
    }

    /// `Agent.sessionId`.
    pub fn session_id(&self) -> Option<String> {
        lock(&self.inner.settings).session_id.clone()
    }

    pub fn set_session_id(&self, session_id: Option<String>) {
        lock(&self.inner.settings).session_id = session_id;
    }

    /// `Agent.thinkingBudgets`.
    pub fn thinking_budgets(&self) -> Option<ThinkingBudgets> {
        lock(&self.inner.settings).thinking_budgets.clone()
    }

    pub fn set_thinking_budgets(&self, thinking_budgets: Option<ThinkingBudgets>) {
        lock(&self.inner.settings).thinking_budgets = thinking_budgets;
    }

    /// `Agent.transport`.
    pub fn transport(&self) -> Option<Transport> {
        lock(&self.inner.settings).transport
    }

    pub fn set_transport(&self, transport: Option<Transport>) {
        lock(&self.inner.settings).transport = transport;
    }

    /// `Agent.timeoutMs`.
    pub fn timeout_ms(&self) -> Option<u64> {
        lock(&self.inner.settings).timeout_ms
    }

    pub fn set_timeout_ms(&self, timeout_ms: Option<u64>) {
        lock(&self.inner.settings).timeout_ms = timeout_ms;
    }

    /// `Agent.streamStartTimeoutMs`.
    pub fn stream_start_timeout_ms(&self) -> Option<u64> {
        lock(&self.inner.settings).stream_start_timeout_ms
    }

    pub fn set_stream_start_timeout_ms(&self, timeout_ms: Option<u64>) {
        lock(&self.inner.settings).stream_start_timeout_ms = timeout_ms;
    }

    /// `Agent.streamKeepAliveTimeoutMs`.
    pub fn stream_keep_alive_timeout_ms(&self) -> Option<u64> {
        lock(&self.inner.settings).stream_keep_alive_timeout_ms
    }

    pub fn set_stream_keep_alive_timeout_ms(&self, timeout_ms: Option<u64>) {
        lock(&self.inner.settings).stream_keep_alive_timeout_ms = timeout_ms;
    }

    /// `Agent.transportSilenceTimeoutMs`.
    pub fn transport_silence_timeout_ms(&self) -> Option<u64> {
        lock(&self.inner.settings).transport_silence_timeout_ms
    }

    pub fn set_transport_silence_timeout_ms(&self, timeout_ms: Option<u64>) {
        lock(&self.inner.settings).transport_silence_timeout_ms = timeout_ms;
    }

    /// `Agent.toolHost`.
    pub fn tool_host(&self) -> Option<Arc<dyn ToolHost>> {
        lock(&self.inner.settings).tool_host.clone()
    }

    pub fn set_tool_host(&self, tool_host: Option<Arc<dyn ToolHost>>) {
        lock(&self.inner.settings).tool_host = tool_host;
    }

    /// `Agent.batchStoreFactory`.
    pub fn batch_store_factory(&self) -> Option<BatchStoreFactory> {
        lock(&self.inner.settings).batch_store_factory.clone()
    }

    pub fn set_batch_store_factory(&self, factory: Option<BatchStoreFactory>) {
        lock(&self.inner.settings).batch_store_factory = factory;
    }

    /// `Agent.afterToolFreeze`.
    pub fn after_tool_freeze(&self) -> Option<AfterToolFreeze> {
        lock(&self.inner.settings).after_tool_freeze.clone()
    }

    pub fn set_after_tool_freeze(&self, after_tool_freeze: Option<AfterToolFreeze>) {
        lock(&self.inner.settings).after_tool_freeze = after_tool_freeze;
    }

    /// `Agent.executionScope`.
    pub fn execution_scope(&self) -> ExecutionScope {
        lock(&self.inner.settings).execution_scope.clone()
    }

    pub fn set_execution_scope(&self, scope: ExecutionScope) {
        lock(&self.inner.settings).execution_scope = scope;
    }

    /// `Agent.getExecutionScope`.
    pub fn set_get_execution_scope(
        &self,
        getter: Option<Arc<dyn Fn() -> ExecutionScope + Send + Sync>>,
    ) {
        lock(&self.inner.settings).get_execution_scope = getter;
    }

    /// `Agent.onExecutionPipeline`.
    pub fn on_execution_pipeline(&self) -> Option<WitnessRecorder> {
        lock(&self.inner.settings).on_execution_pipeline.clone()
    }

    pub fn set_on_execution_pipeline(&self, recorder: Option<WitnessRecorder>) {
        lock(&self.inner.settings).on_execution_pipeline = recorder;
    }

    /// `Agent.maxRetryDelayMs`.
    pub fn max_retry_delay_ms(&self) -> Option<u64> {
        lock(&self.inner.settings).max_retry_delay_ms
    }

    pub fn set_max_retry_delay_ms(&self, max_retry_delay_ms: Option<u64>) {
        lock(&self.inner.settings).max_retry_delay_ms = max_retry_delay_ms;
    }

    /// `Agent.toolExecution`.
    pub fn tool_execution(&self) -> ToolExecutionMode {
        lock(&self.inner.settings).tool_execution
    }

    pub fn set_tool_execution(&self, tool_execution: ToolExecutionMode) {
        lock(&self.inner.settings).tool_execution = tool_execution;
    }

    /// `Agent.removedToolHints`.
    pub fn removed_tool_hints(&self) -> BTreeMap<String, String> {
        lock(&self.inner.settings).removed_tool_hints.clone()
    }

    pub fn set_removed_tool_hints(&self, hints: BTreeMap<String, String>) {
        lock(&self.inner.settings).removed_tool_hints = hints;
    }

    /// `Agent.resolveUnknownToolCall`.
    pub fn set_resolve_unknown_tool_call(&self, resolver: Option<ResolveUnknownToolCall>) {
        lock(&self.inner.settings).resolve_unknown_tool_call = resolver;
    }

    /// `Agent.abortServerSideFallback`.
    pub fn abort_server_side_fallback(&self) -> Option<bool> {
        lock(&self.inner.settings).abort_server_side_fallback
    }

    pub fn set_abort_server_side_fallback(&self, abort_server_side_fallback: Option<bool>) {
        lock(&self.inner.settings).abort_server_side_fallback = abort_server_side_fallback;
    }

    /// `Agent.cursorExecHandlers`.
    pub fn set_cursor_exec_handlers(&self, handlers: Option<CursorExecHandlersConfig>) {
        lock(&self.inner.settings).cursor_exec_handlers = handlers;
    }

    /// `onPayload`, forwarded to the stream function.
    pub fn set_on_payload(&self, on_payload: Option<OnPayload>) {
        lock(&self.inner.settings).on_payload = on_payload;
    }

    /// `onResponse`, forwarded to the stream function.
    pub fn set_on_response(&self, on_response: Option<OnResponse>) {
        lock(&self.inner.settings).on_response = on_response;
    }
}

/// `Agent.prompt(input)` accepts text (+images), a single message, or a batch.
///
/// The union mirrors the TS overloads; the variants differ in size only because a batch carries a
/// `Vec`, so the enum keeps the TS shape instead of boxing one arm.
#[allow(clippy::large_enum_variant)]
#[derive(Clone)]
pub enum AgentPromptInput {
    Text {
        text: String,
        images: Vec<ImageContent>,
    },
    Message(AgentMessage),
    Messages(Vec<AgentMessage>),
}

impl AgentPromptInput {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text {
            text: text.into(),
            images: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Default)]
struct PromptRunOptions {
    skip_initial_steering_poll: bool,
    initial_request_timeout_ms: Option<u64>,
    initial_request_stream_start_timeout_ms: Option<u64>,
}

/// Unused marker so the empty-usage helper stays part of the ported surface.
pub fn empty_failure_usage() -> Usage {
    empty_usage()
}

/// An `AgentEvent` sink that forwards into an `Agent`'s listener pipeline.
pub fn agent_event_sink(agent: Agent) -> AgentEventSink {
    Arc::new(move |event| {
        let agent = agent.clone();
        Box::pin(async move { agent.process_events(event).await })
    })
}

/// The state half of `processEvents`: what one loop event changes in the agent state.
fn reduce_event(state: &mut AgentState, event: &AgentEvent) {
    match event {
        AgentEvent::MessageStart { message, .. } | AgentEvent::MessageUpdate { message, .. } => {
            state.streaming_message = Some(message.clone());
        }
        AgentEvent::MessageEnd { message } => {
            state.streaming_message = None;
            state.push_message(message.clone());
        }
        AgentEvent::ToolExecutionStart { tool_call_id, .. } => {
            state.pending_tool_calls.insert(tool_call_id.clone());
        }
        AgentEvent::ToolExecutionEnd { tool_call_id, .. } => {
            state.pending_tool_calls.remove(tool_call_id);
        }
        AgentEvent::TurnEnd { message, .. } => {
            if let Some(assistant) = message.as_assistant()
                && let Some(error_message) = assistant.error_message.clone()
                && !error_message.is_empty()
            {
                state.error_message = Some(error_message);
                state.provider_diagnostic = assistant
                    .provider_diagnostic
                    .as_ref()
                    .and_then(maho_ai::types::sanitize_provider_diagnostic);
            }
        }
        AgentEvent::AgentEnd { .. } => {
            state.streaming_message = None;
        }
        _ => {}
    }
}

/// The sink a run's loop writes into: its events are dropped once the run is no longer the active one.
fn run_event_sink(agent: Agent, run_signal: Option<AbortSignal>) -> AgentEventSink {
    Arc::new(move |event| {
        let agent = agent.clone();
        let run_signal = run_signal.clone();
        Box::pin(async move {
            agent
                .emit_run_event(
                    maho_ai::utils::assistant_capture::Captured::bare(event),
                    run_signal.as_ref(),
                )
                .await;
        })
    })
}

/// The serialized `type` of an event, for diagnostics.
fn agent_event_type(event: &AgentEvent) -> &'static str {
    match event {
        AgentEvent::AgentStart => "agent_start",
        AgentEvent::AgentEnd { .. } => "agent_end",
        AgentEvent::TurnStart => "turn_start",
        AgentEvent::TurnEnd { .. } => "turn_end",
        AgentEvent::MessageStart { .. } => "message_start",
        AgentEvent::MessageUpdate { .. } => "message_update",
        AgentEvent::MessageEnd { .. } => "message_end",
        AgentEvent::ToolExecutionStart { .. } => "tool_execution_start",
        AgentEvent::ToolExecutionUpdate { .. } => "tool_execution_update",
        AgentEvent::ToolExecutionEnd { .. } => "tool_execution_end",
    }
}

#[allow(dead_code)]
fn unused_marker(
    _: &AtomicU64,
    _: &AfterToolCallContext,
    _: &AfterToolCallResult,
    _: &BeforeToolCallContext,
    _: &BeforeToolCallResult,
) {
}

#[cfg(test)]
mod queue_ownership_tests {
    use super::*;

    fn options() -> AgentOptions {
        AgentOptions {
            stream_fn: Some(Arc::new(|_, _, _| {
                panic!("queue ownership tests must not request a provider stream")
            })),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn provider_diagnostic_follows_error_projection_and_reset_lifecycle() {
        // Given: a terminal provider failure with structured quota evidence.
        let agent = Agent::new(options());
        let diagnostic = maho_ai::types::ProviderDiagnostic {
            resets_at: None,
            category: maho_ai::types::ProviderDiagnosticCategory::Quota,
            http_status: Some(429),
            code: Some("insufficient_quota".into()),
            evidence: maho_ai::types::ProviderDiagnosticEvidence::StructuredCode,
        };
        let message = crate::assistant_terminal_state::create_terminal_failure_assistant_message(
            &default_model(),
            maho_ai::types::StopReason::Error,
            &crate::assistant_terminal_state::AgentStreamError::ProviderFailure {
                message: "failure".into(),
                diagnostic: diagnostic.clone(),
            },
            None,
        );
        // When: the terminal event is projected into public state.
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            agent.process_events(AgentEvent::TurnEnd {
                message: maho_ai::types::Message::Assistant(std::sync::Arc::new(message)).into(),
                tool_results: Vec::new(),
            }),
        )
        .await
        .expect("bounded event projection");
        // Then: the structured cause is public and reset removes it with the error.
        assert_eq!(agent.state().provider_diagnostic, Some(diagnostic));
        agent.reset();
        assert!(agent.state().provider_diagnostic.is_none());
        assert!(agent.state().error_message.is_none());
    }

    struct RejectConsumption;

    impl QueuedInputPort for RejectConsumption {
        fn claim(
            &self,
            _: PendingQueue,
            drain: QueuedDrain,
        ) -> maho_ai::types::BoxFuture<'static, Vec<AgentMessage>> {
            Box::pin(async move { drain() })
        }

        fn release(
            &self,
            _: PendingQueue,
            _: Vec<AgentMessage>,
            give_back: QueuedGiveBack,
        ) -> maho_ai::types::BoxFuture<'static, ()> {
            Box::pin(async move {
                (give_back.restore)();
            })
        }

        fn commit_consumption(
            &self,
            _: PendingQueue,
            _: Vec<AgentMessage>,
        ) -> maho_ai::types::BoxFuture<'static, Result<(), String>> {
            Box::pin(async { Err("not durable".into()) })
        }
    }

    #[tokio::test]
    async fn queue_first_continuation_restores_rejected_consumption() {
        // Given: a queue owner that refuses durable consumption.
        let agent = Agent::new(AgentOptions {
            queued_input_port: Some(Arc::new(RejectConsumption)),
            ..options()
        });
        let message = agent
            .normalize_prompt_input(AgentPromptInput::text("queued"))
            .remove(0);
        agent.steer(message);
        // When: continuation tries to admit that queue as its initial prompt.
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            agent.continue_with_queued_messages(AgentContinuationOptions::default()),
        )
        .await
        .expect("bounded continuation")
        .expect("continuation admitted");
        // Then: input is restored, never emitted, and the run settles.
        assert!(agent.has_queued_messages());
        assert!(
            !agent
                .state()
                .messages()
                .iter()
                .any(|message| message.role() == "user")
        );
        assert!(!agent.is_streaming());
    }

    #[test]
    fn clear_after_claim_prevents_give_back() {
        // Given: a give-back token from the current queue generation.
        let agent = Agent::new(options());
        let messages = agent.normalize_prompt_input(AgentPromptInput::text("claimed"));
        let generation = lock(&agent.inner.steering_queue).clear_generation();
        let give_back = agent.give_back(PendingQueue::Steering, messages, generation);
        // When: the owner clears the queue after the claim.
        agent.clear_steering_queue();
        // Then: both admission checks reject restoration.
        assert!(!(give_back.restorable)());
        assert!(!(give_back.restore)());
        assert!(!agent.has_queued_messages());
    }

    #[test]
    fn with_tools_and_with_state_read_the_same_values_as_state() {
        let agent = Agent::new(options());
        let tool = AgentTool {
            label: "Probe".to_owned(),
            prepare_arguments: None,
            execute: Arc::new(|_id, _args, _signal, _on_update| {
                Box::pin(async { crate::types::AgentToolResult::text("ok") })
            }),
            replay: None,
            execution_mode: None,
            tool: maho_ai::types::Tool {
                name: "probe".to_owned(),
                description: "probe tool".to_owned(),
                parameters: serde_json::json!({"type": "object"}),
                output_schema: None,
                freeform: None,
                constrained_sampling: None,
            },
        };
        agent.set_tools(vec![tool]);
        agent.set_system_prompt("system");
        agent.set_messages(agent.normalize_prompt_input(AgentPromptInput::text("hello")));
        let snapshot = agent.state();
        let names = agent.with_tools(|tools| {
            tools
                .iter()
                .map(|tool| {
                    (
                        tool.name().to_owned(),
                        tool.label.clone(),
                        tool.tool.clone(),
                    )
                })
                .collect::<Vec<_>>()
        });
        let expected = snapshot
            .tools()
            .iter()
            .map(|tool| {
                (
                    tool.name().to_owned(),
                    tool.label.clone(),
                    tool.tool.clone(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(names, expected);
        assert_eq!(names.len(), 1);
        let (system_prompt, model_id, message_count) = agent.with_state(|state| {
            (
                state.system_prompt.clone(),
                state.model.id.clone(),
                state.messages().len(),
            )
        });
        assert_eq!(system_prompt, snapshot.system_prompt);
        assert_eq!(model_id, snapshot.model.id);
        assert_eq!(message_count, 1);
        assert_eq!(message_count, snapshot.messages().len());
    }

    #[test]
    fn appending_equals_assigning_the_extended_copy_and_moves_the_revision_once() {
        let first = Agent::new(options());
        let second = Agent::new(options());
        let held = first.normalize_prompt_input(AgentPromptInput::text("held"));
        let added = first.normalize_prompt_input(AgentPromptInput::text("added"));
        first.set_messages(held.clone());
        second.set_messages(held.clone());

        let mut extended = second.with_messages(<[AgentMessage]>::to_vec);
        extended.extend(added.clone());
        second.set_messages(extended);
        let before = first.with_messages_at_revision(|_, revision| revision);
        first.append_messages(added);

        let (messages, revision) =
            first.with_messages_at_revision(|messages, revision| (messages.to_vec(), revision));
        assert_eq!(messages, second.with_messages(<[AgentMessage]>::to_vec));
        assert_eq!(revision, before.wrapping_add(1));
        assert_eq!(
            revision,
            second.with_messages_at_revision(|_, revision| revision)
        );
        // A commit read before the append is refused, as after `set_messages`.
        assert!(!first.set_messages_if_unchanged(before, held));
    }

    #[test]
    fn a_transcript_commit_is_refused_once_the_transcript_moved() {
        let agent = Agent::new(options());
        let first = agent.normalize_prompt_input(AgentPromptInput::text("first"));
        let derived = agent.normalize_prompt_input(AgentPromptInput::text("derived"));
        let revision = agent.with_messages_at_revision(|_, revision| revision);
        // Any assignment between the read and the commit invalidates the read revision.
        agent.set_messages(first.clone());
        assert!(!agent.set_messages_if_unchanged(revision, derived.clone()));
        assert_eq!(agent.state().messages(), first.as_slice());
        // A commit against the current revision lands.
        let revision = agent.with_messages_at_revision(|_, revision| revision);
        assert!(agent.set_messages_if_unchanged(revision, derived.clone()));
        assert_eq!(agent.state().messages(), derived.as_slice());
    }
}
