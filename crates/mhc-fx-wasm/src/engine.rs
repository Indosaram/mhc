//! Multi-session JSONL RPC host (`FxEngineHost`) for `wasm32-unknown-unknown` and native clouds,
//! backed directly by `maho-agent` (`Agent` + `durable::SessionStore`), `maho-ai`, and
//! `maho-rpc-proto` framing/validation.
//!
//! Speaks the wire protocol required by `ferryx-hub`'s `MhcSupervisor` (`get_protocol_info`
//! with `"mode": "multi"`, `set_client_info`, `open_session`, `prompt` with pre-turn
//! `disposition: "started"` / `"steered"` / `"queued"`, `steer`, `follow_up`, `get_state`,
//! `abort`, `close_session`, `extension_request`, `extension_ui_response`) plus `machine_op_v1`
//! remote tool delegation to `mhc-hand`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use maho_agent::agent::{AgentListener, AgentOptions, AgentPromptInput, AgentSubscription};
use maho_agent::durable::{
    DurableStore, DurableStoreError, DurableStoreOptions, SessionHeader, SessionStore,
    StoreSnapshot, StoredEntry, create_memory_store_medium, open_memory_store, open_session_store,
};
use maho_agent::types::identity_convert_to_llm;
use maho_agent::{Agent, AgentEvent, AgentMessage, PartialAgentState, StreamFn};
use maho_ai::types::{Message, Model, StopReason, UserContent, UserMessage};
use maho_ext_ferryx_agent_state::{CloudStatePublisher, StateSink};
use maho_rpc_proto::jsonl::MAX_RPC_LINE_CHARACTERS;
use maho_rpc_proto::machine_op::wire::MACHINE_OP_CAPABILITY;
use maho_rpc_proto::rpc_input_validation::{
    parse_tools_exclude, rpc_command_payload_error, rpc_command_shape_error,
    rpc_message_length_error, session_context_error,
};
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;

use crate::memory::OwnerMemoryLedger;
use crate::tools::{
    JsonlRelayTransport, MachineOpTransport, OutboundEmitter, PendingReplies,
    SUPERVISOR_WORK_REPLY_REQUEST, SessionToolContext, build_session_tools, deliver_work_reply,
};

pub const SERVER_VERSION: &str = "mhc-fx-wasm/0.2.0";
pub const PROTOCOL_VERSION: u32 = 2;
const MAX_TOOL_STEPS: usize = 32;

/// Full capability set advertised by `mhc-fx-wasm` to `ferryx-hub`.
pub const ADVERTISED_CAPABILITIES: [&str; 11] = [
    "multi_session",
    "session_context",
    "durable_session_id",
    "memory_write_deny",
    "memory_write_deny_effects",
    "effect_tools_deny",
    "tools_exclude",
    "memory_receipts",
    "memory_forget",
    "supervisor_work_tools",
    MACHINE_OP_CAPABILITY,
];

#[derive(Clone, Debug)]
pub struct ModelDefaults {
    pub provider: String,
    pub model_id: String,
    pub api: String,
    pub base_url: String,
    pub api_key: Option<String>,
}

impl Default for ModelDefaults {
    fn default() -> Self {
        Self {
            provider: "openai".to_owned(),
            model_id: "gpt-4.1-mini".to_owned(),
            api: "openai-completions".to_owned(),
            base_url: "https://api.openai.com/v1".to_owned(),
            api_key: None,
        }
    }
}

#[derive(Clone, Default)]
pub struct FxEngineOptions {
    pub model_defaults: ModelDefaults,
    /// Optional custom `maho_agent::StreamFn` override (defaults to `maho_ai::compat::stream_simple`).
    pub stream_fn: Option<StreamFn>,
    pub state_sink: Option<StateSink>,
    pub hand_transport: Option<Arc<dyn MachineOpTransport>>,
    pub default_system_prompt: Option<String>,
    /// Optional persistent `DurableStore` backend (defaults to in-memory `open_memory_store`).
    pub durable_store: Option<Arc<dyn DurableStore>>,
}

struct LiveSession {
    durable_id: String,
    cwd: String,
    context: BTreeMap<String, String>,
    provider: String,
    model_id: String,
    publisher: CloudStatePublisher,
    agent: Agent,
    subscription: AgentSubscription,
    step_counter: Arc<AtomicUsize>,
    hydrated: bool,
    in_flight: bool,
}

pub struct FxEngineHost {
    emit: OutboundEmitter,
    options: RwLock<FxEngineOptions>,
    client_capabilities: Mutex<HashSet<String>>,
    sessions: Mutex<HashMap<String, LiveSession>>,
    durable_store: Arc<dyn DurableStore>,
    claimed_store: AsyncMutex<Option<(u64, SessionStore)>>,
    memory: OwnerMemoryLedger,
    work_pending: PendingReplies,
    ui_pending: PendingReplies,
    relay_pending: PendingReplies,
    default_relay: Arc<dyn MachineOpTransport>,
    next_handle: AtomicU64,
    entry_seq: AtomicU64,
}

impl FxEngineHost {
    pub fn new(emit: OutboundEmitter, mut options: FxEngineOptions) -> Arc<Self> {
        maho_ai::compat::register_builtin_api_providers();

        let relay_pending: PendingReplies = Arc::default();
        let default_relay: Arc<dyn MachineOpTransport> = Arc::new(JsonlRelayTransport::new(
            emit.clone(),
            relay_pending.clone(),
        ));
        if options.hand_transport.is_none() {
            options.hand_transport = Some(default_relay.clone());
        }
        let mut initial_caps = HashSet::new();
        initial_caps.insert("extension_events".to_owned());

        let durable_store: Arc<dyn DurableStore> =
            options.durable_store.clone().unwrap_or_else(|| {
                Arc::new(open_memory_store(
                    create_memory_store_medium(),
                    DurableStoreOptions::default(),
                ))
            });

        Arc::new(Self {
            emit,
            options: RwLock::new(options),
            client_capabilities: Mutex::new(initial_caps),
            sessions: Mutex::new(HashMap::new()),
            durable_store,
            claimed_store: AsyncMutex::new(None),
            memory: OwnerMemoryLedger::new(),
            work_pending: Arc::default(),
            ui_pending: Arc::default(),
            relay_pending,
            default_relay,
            next_handle: AtomicU64::new(0),
            entry_seq: AtomicU64::new(0),
        })
    }

    /// Lazily claims an owner epoch strictly above `min_epoch` on the underlying async
    /// `DurableStore` and returns the bound `(epoch, SessionStore)`.
    async fn ensure_claimed_above(
        &self,
        min_epoch: u64,
    ) -> Result<(u64, SessionStore), DurableStoreError> {
        let mut guard = self.claimed_store.lock().await;
        if let Some((epoch, store)) = guard.as_ref()
            && *epoch > min_epoch
        {
            return Ok((*epoch, store.clone()));
        }
        let mut current = self.durable_store.read_epoch().await?;
        let target = current.max(min_epoch).saturating_add(1);
        while current < target {
            let next = current.saturating_add(1);
            self.durable_store.claim(current, next).await?;
            current = next;
        }
        let store = open_session_store(Arc::clone(&self.durable_store), current);
        *guard = Some((current, store.clone()));
        Ok((current, store))
    }

    /// Exports a full durable store snapshot for host-side persistence (e.g. Cloudflare DO / KV).
    pub async fn export_snapshot(&self) -> Result<StoreSnapshot, DurableStoreError> {
        self.durable_store.export_snapshot().await
    }

    /// Imports a previously exported durable store snapshot under an epoch strictly above
    /// `snapshot.epoch`, as required by `maho_agent::durable::DurableStore::import_snapshot`.
    pub async fn import_snapshot(&self, snapshot: StoreSnapshot) -> Result<(), DurableStoreError> {
        let (epoch, _) = self.ensure_claimed_above(snapshot.epoch).await?;
        self.durable_store.import_snapshot(epoch, snapshot).await
    }

    pub fn update_model_defaults(&self, defaults: ModelDefaults) {
        let mut opts = self.options.write().unwrap_or_else(PoisonError::into_inner);
        opts.model_defaults = defaults;
    }

    /// Number of currently pending remote `machine_op` relay calls (exposed for leak assertions).
    pub fn pending_relay_count(&self) -> usize {
        self.relay_pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// Ingests a single raw JSONL line from the hub or relay peer, enforcing `maho-rpc-proto`'s
    /// `MAX_RPC_LINE_CHARACTERS` UTF-16 limit.
    pub fn ingest_line(self: &Arc<Self>, line: &str) {
        if line.encode_utf16().count() > MAX_RPC_LINE_CHARACTERS {
            self.send_refused(
                None,
                "unknown",
                "record_too_large",
                &format!("RPC line exceeds maximum of {MAX_RPC_LINE_CHARACTERS} UTF-16 code units"),
            );
            return;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return;
        }
        let Ok(record) = serde_json::from_str::<Value>(trimmed) else {
            return;
        };
        self.ingest_record(record);
    }

    /// Dispatches one parsed JSONL command/response object using `maho-rpc-proto` validation.
    pub fn ingest_record(self: &Arc<Self>, record: Value) {
        if let Some(shape_err) = rpc_command_shape_error(&record) {
            self.send_refused(None, "unknown", "invalid_request", shape_err);
            return;
        }
        let Some(obj) = record.as_object() else {
            return;
        };
        let id = obj.get("id").and_then(Value::as_str).map(str::to_owned);
        let Some(kind) = obj.get("type").and_then(Value::as_str) else {
            if let Some(id) = id {
                self.send_refused(
                    Some(&id),
                    "unknown",
                    "invalid_request",
                    "missing string type",
                );
            }
            return;
        };

        if let Some(payload_err) = rpc_command_payload_error(&record) {
            self.send_refused(id.as_deref(), kind, "invalid_request", payload_err);
            return;
        }
        if let Some(len_err) = rpc_message_length_error(&record) {
            self.send_refused(id.as_deref(), kind, "invalid_request", &len_err);
            return;
        }

        match kind {
            "get_protocol_info" => {
                self.send_ok(
                    id.as_deref(),
                    "get_protocol_info",
                    json!({
                        "mode": "multi",
                        "lifecycle": "ready",
                        "protocolVersion": PROTOCOL_VERSION,
                        "serverVersion": SERVER_VERSION,
                        "capabilities": ADVERTISED_CAPABILITIES,
                    }),
                );
            }
            "set_client_info" => {
                if let Some(caps) = obj.get("capabilities").and_then(Value::as_array) {
                    let mut guard = self
                        .client_capabilities
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    guard.clear();
                    for cap in caps.iter().filter_map(Value::as_str) {
                        guard.insert(cap.to_owned());
                    }
                }
                self.send_ok(id.as_deref(), "set_client_info", json!({}));
            }
            "open_session" => self.handle_open_session(id.as_deref(), obj),
            "prompt" => self.handle_prompt(id.as_deref(), obj),
            "steer" => self.handle_queued_input(id.as_deref(), "steer", obj, true),
            "follow_up" => self.handle_queued_input(id.as_deref(), "follow_up", obj, false),
            "get_state" => self.handle_get_state(id.as_deref(), obj),
            "abort" => self.handle_abort(id.as_deref(), obj),
            "close_session" => self.handle_close_session(id.as_deref(), obj),
            "extension_request" => self.handle_extension_request(id.as_deref(), obj),
            "extension_ui_response" => self.handle_ui_response(obj),
            "response" => {
                if let Some(resp_id) = id {
                    let tx = self
                        .relay_pending
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(&resp_id);
                    if let Some(tx) = tx {
                        let _ = tx.send(record);
                    }
                }
            }
            other => {
                self.send_refused(
                    id.as_deref(),
                    other,
                    "unsupported_command",
                    &format!("unsupported RPC command '{other}'"),
                );
            }
        }
    }

    fn is_session_open(&self, handle: &str) -> bool {
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(handle)
    }

    fn handle_open_session(
        self: &Arc<Self>,
        id: Option<&str>,
        obj: &serde_json::Map<String, Value>,
    ) {
        let context = match extract_validated_session_context(obj.get("context")) {
            Ok(ctx) => ctx,
            Err(problem) => {
                self.send_refused(id, "open_session", "invalid_session_context", &problem);
                return;
            }
        };
        let cwd = obj
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("/workspace")
            .to_owned();
        let durable_id = obj
            .get("durableSessionId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

        let opts = self
            .options
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let provider = obj
            .get("provider")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| opts.model_defaults.provider.clone());
        let model_id = obj
            .get("modelId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| opts.model_defaults.model_id.clone());

        let handle_num = self.next_handle.fetch_add(1, Ordering::SeqCst) + 1;
        let handle = format!("fx-sess-{handle_num}");

        let publisher = self.make_state_publisher(&handle, opts.state_sink.clone());
        publisher.session_started(Some(&durable_id));

        let model = resolve_runtime_model(&provider, &model_id, &opts.model_defaults);
        let stream_fn: StreamFn = opts.stream_fn.clone().unwrap_or_else(|| {
            Arc::new(|m, ctx, stream_opts| {
                maho_ai::compat::stream_simple(m, ctx, stream_opts.map(|o| o.simple))
            })
        });
        let api_key = opts.model_defaults.api_key.clone();
        let get_api_key = api_key.map(|key| -> maho_agent::GetApiKey {
            Arc::new(move |_provider: String| {
                let key = key.clone();
                Box::pin(async move { Ok(Some(key)) })
            })
        });
        let step_counter = Arc::new(AtomicUsize::new(0));
        let counter_for_loop = Arc::clone(&step_counter);
        let should_stop_after_turn = Arc::new(move |_turn_ctx, _signal| {
            let steps = counter_for_loop.fetch_add(1, Ordering::SeqCst) + 1;
            Box::pin(async move { steps >= MAX_TOOL_STEPS })
                as maho_ai::types::BoxFuture<'static, bool>
        });

        let base_prompt = context
            .get("system_prompt")
            .cloned()
            .or(opts.default_system_prompt.clone())
            .unwrap_or_else(|| "You are Maho Code (mhc), an autonomous coding agent.".to_owned());

        let agent = Agent::new(AgentOptions {
            initial_state: Some(PartialAgentState {
                system_prompt: Some(base_prompt),
                model: Some(model),
                ..PartialAgentState::default()
            }),
            convert_to_llm: Some(identity_convert_to_llm()),
            stream_fn: Some(stream_fn),
            get_api_key,
            should_stop_after_turn: Some(should_stop_after_turn),
            session_id: Some(durable_id.clone()),
            ..AgentOptions::default()
        });

        let event_host = Arc::clone(self);
        let event_handle = handle.clone();
        let event_provider = provider.clone();
        let event_model_id = model_id.clone();
        let listener: AgentListener = Arc::new(move |event: AgentEvent, _signal| {
            if event_host.is_session_open(&event_handle) {
                event_host.emit_agent_event(&event_handle, &event_provider, &event_model_id, event);
            }
            Box::pin(async {})
        });
        let subscription = agent.subscribe(listener);

        let session = LiveSession {
            durable_id: durable_id.clone(),
            cwd,
            context,
            provider,
            model_id,
            publisher,
            agent,
            subscription,
            step_counter,
            hydrated: false,
            in_flight: false,
        };
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(handle.clone(), session);

        // Invariant 2: `data.state.sessionId` MUST equal `durableSessionId`.
        self.send_ok(
            id,
            "open_session",
            json!({
                "sessionId": handle,
                "state": {
                    "sessionId": durable_id,
                }
            }),
        );
    }

    fn handle_prompt(self: &Arc<Self>, id: Option<&str>, obj: &serde_json::Map<String, Value>) {
        let Some(handle) = obj.get("sessionId").and_then(Value::as_str) else {
            self.send_refused(id, "prompt", "invalid_request", "prompt requires sessionId");
            return;
        };
        let Some(message_text) = obj.get("message").and_then(Value::as_str) else {
            self.send_refused(id, "prompt", "invalid_request", "prompt requires message");
            return;
        };
        let streaming_behavior = obj.get("streamingBehavior").and_then(Value::as_str);

        let user_prompt = AgentMessage::Llm(Message::User(UserMessage {
            details: None,
            content: UserContent::Text(message_text.to_owned()),
            timestamp: maho_ai::wasm_rt::now_ms(),
        }));

        let (durable_id, cwd, session_context, publisher, agent, needs_hydrate) = {
            let mut guard = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(session) = guard.get_mut(handle) else {
                self.send_refused(
                    id,
                    "prompt",
                    "unknown_session",
                    &format!("session '{handle}' is not open"),
                );
                return;
            };
            if session.in_flight {
                match streaming_behavior {
                    Some("steer") => {
                        session.agent.steer(user_prompt);
                        drop(guard);
                        self.send_ok(id, "prompt", json!({ "disposition": "steered" }));
                        return;
                    }
                    Some("followUp") => {
                        session.agent.follow_up(user_prompt);
                        drop(guard);
                        self.send_ok(id, "prompt", json!({ "disposition": "queued" }));
                        return;
                    }
                    _ => {
                        drop(guard);
                        self.send_refused(
                            id,
                            "prompt",
                            "session_busy",
                            "a turn is already running on this session; specify streamingBehavior \"steer\" or \"followUp\"",
                        );
                        return;
                    }
                }
            }
            session.in_flight = true;
            session.step_counter.store(0, Ordering::SeqCst);
            let needs_hydrate = !session.hydrated;
            session.hydrated = true;
            (
                session.durable_id.clone(),
                session.cwd.clone(),
                session.context.clone(),
                session.publisher.clone(),
                session.agent.clone(),
                needs_hydrate,
            )
        };

        // Invariant 3: emit `disposition: "started"` BEFORE spawning turn events so `fxReceivedAt`
        // ordering places every turn event strictly after prompt acceptance.
        self.send_ok(id, "prompt", json!({ "disposition": "started" }));

        let opts = self
            .options
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let ext_events = self
            .client_capabilities
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains("extension_events");

        let hand_transport = opts
            .hand_transport
            .clone()
            .unwrap_or_else(|| self.default_relay.clone());

        let tool_ctx = SessionToolContext {
            handle: handle.to_owned(),
            durable_id: durable_id.clone(),
            cwd,
            context: session_context.clone(),
            extension_events_enabled: ext_events,
            emit: self.emit.clone(),
            work_pending: self.work_pending.clone(),
            ui_pending: self.ui_pending.clone(),
            publisher: publisher.clone(),
            hand_transport,
        };
        let tools = build_session_tools(&tool_ctx);

        let base_prompt = session_context
            .get("system_prompt")
            .cloned()
            .or(opts.default_system_prompt.clone())
            .unwrap_or_else(|| "You are Maho Code (mhc), an autonomous coding agent.".to_owned());
        let system_prompt = match self.memory.active_memory_prompt(&durable_id) {
            Some(mem_block) => format!("{base_prompt}\n\n{mem_block}"),
            None => base_prompt,
        };

        let host = Arc::clone(self);
        let handle_owned = handle.to_owned();
        let raw_user_text = message_text.to_owned();

        maho_ai::wasm_rt::spawn_detached(async move {
            publisher.turn_started(Some(&durable_id));

            let durable_handle = match host.ensure_claimed_above(0).await {
                Ok((_, session_store)) => {
                    let header: SessionHeader = serde_json::Map::new();
                    session_store.open(&durable_id, header).await.ok()
                }
                Err(_) => None,
            };

            if needs_hydrate && let Some(dh) = &durable_handle {
                let prior_messages: Vec<AgentMessage> = dh
                    .entries()
                    .into_iter()
                    .filter_map(|e| serde_json::from_str::<AgentMessage>(&e.line).ok())
                    .collect();
                if !prior_messages.is_empty() {
                    agent.set_messages(prior_messages);
                }
            }

            agent.set_system_prompt(system_prompt);
            agent.set_tools(tools);

            let prior_len = agent.message_count();
            agent.prompt(AgentPromptInput::Message(user_prompt)).await;

            // Always persist multi-turn session transcript regardless of `memory_write`.
            // `memory_write: "deny"` restricts long-term owner memory mutations only.
            let state_after = agent.state();
            if let Some(dh) = &durable_handle {
                let all_messages = state_after.messages();
                if all_messages.len() > prior_len {
                    let mut to_append = Vec::with_capacity(all_messages.len() - prior_len);
                    for msg in &all_messages[prior_len..] {
                        if let Ok(val) = serde_json::to_value(msg)
                            && let Ok(line) = serde_json::to_string(&val)
                        {
                            let seq = host.entry_seq.fetch_add(1, Ordering::SeqCst) + 1;
                            to_append.push(StoredEntry {
                                key: format!("entry-{seq}"),
                                line,
                            });
                        }
                    }
                    if !to_append.is_empty() {
                        let _ = dh.append(to_append).await;
                    }
                }
            }

            let allow_memory =
                session_context.get("memory_write").map(String::as_str) != Some("deny");
            if allow_memory && state_after.error_message.is_none() {
                host.memory.record_ingest(&durable_id, &raw_user_text);
            }

            let still_open = {
                let mut guard = host.sessions.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(live) = guard.get_mut(&handle_owned) {
                    live.in_flight = false;
                    true
                } else {
                    false
                }
            };

            if still_open {
                publisher.turn_settled(Some(&durable_id));
                (host.emit)(json!({
                    "type": "agent_settled",
                    "sessionId": handle_owned,
                }));
            }
        });
    }

    fn handle_queued_input(
        &self,
        id: Option<&str>,
        command: &str,
        obj: &serde_json::Map<String, Value>,
        is_steer: bool,
    ) {
        let Some(handle) = obj.get("sessionId").and_then(Value::as_str) else {
            self.send_refused(
                id,
                command,
                "invalid_request",
                &format!("{command} requires sessionId"),
            );
            return;
        };
        let Some(message_text) = obj.get("message").and_then(Value::as_str) else {
            self.send_refused(
                id,
                command,
                "invalid_request",
                &format!("{command} requires message"),
            );
            return;
        };
        let msg = AgentMessage::Llm(Message::User(UserMessage {
            details: None,
            content: UserContent::Text(message_text.to_owned()),
            timestamp: maho_ai::wasm_rt::now_ms(),
        }));
        let agent = {
            let guard = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(session) = guard.get(handle) else {
                self.send_refused(
                    id,
                    command,
                    "unknown_session",
                    &format!("session '{handle}' is not open"),
                );
                return;
            };
            session.agent.clone()
        };
        if is_steer {
            agent.steer(msg);
            self.send_ok(id, command, json!({ "disposition": "steered" }));
        } else {
            agent.follow_up(msg);
            self.send_ok(id, command, json!({ "disposition": "queued" }));
        }
    }

    fn handle_get_state(&self, id: Option<&str>, obj: &serde_json::Map<String, Value>) {
        let Some(handle) = obj.get("sessionId").and_then(Value::as_str) else {
            self.send_refused(
                id,
                "get_state",
                "invalid_request",
                "get_state requires sessionId",
            );
            return;
        };
        let (durable_id, provider, model_id, (is_streaming, message_count, error_message)) = {
            let guard = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(session) = guard.get(handle) else {
                self.send_refused(
                    id,
                    "get_state",
                    "unknown_session",
                    &format!("session '{handle}' is not open"),
                );
                return;
            };
            (
                session.durable_id.clone(),
                session.provider.clone(),
                session.model_id.clone(),
                session.agent.with_state(|state| {
                    (
                        state.is_streaming,
                        state.messages().len(),
                        state.error_message.clone(),
                    )
                }),
            )
        };
        self.send_ok(
            id,
            "get_state",
            json!({
                "sessionId": durable_id,
                "isStreaming": is_streaming,
                "messageCount": message_count,
                "provider": provider,
                "modelId": model_id,
                "errorMessage": error_message,
            }),
        );
    }

    fn emit_agent_event(
        &self,
        handle: &str,
        session_provider: &str,
        session_model_id: &str,
        event: AgentEvent,
    ) {
        match event {
            AgentEvent::MessageStart { message, streaming } => {
                if let Ok(mut wire_msg) = serde_json::to_value(&message) {
                    stamp_session_model(&mut wire_msg, session_provider, session_model_id);
                    (self.emit)(json!({
                        "type": "message_start",
                        "sessionId": handle,
                        "streaming": streaming,
                        "message": wire_msg,
                    }));
                }
            }
            AgentEvent::MessageUpdate {
                message,
                assistant_message_event,
            } => {
                if let (Ok(mut wire_msg), Ok(wire_ev)) = (
                    serde_json::to_value(&message),
                    serde_json::to_value(&assistant_message_event),
                ) {
                    stamp_session_model(&mut wire_msg, session_provider, session_model_id);
                    (self.emit)(json!({
                        "type": "message_update",
                        "sessionId": handle,
                        "message": wire_msg,
                        "assistantMessageEvent": wire_ev,
                    }));
                }
            }
            AgentEvent::MessageEnd { message } => {
                if let Ok(mut wire_msg) = serde_json::to_value(&message) {
                    stamp_session_model(&mut wire_msg, session_provider, session_model_id);
                    (self.emit)(json!({
                        "type": "message_end",
                        "sessionId": handle,
                        "message": wire_msg,
                    }));
                }
            }
            AgentEvent::ToolExecutionStart {
                tool_call_id,
                tool_name,
                args,
                ..
            } => {
                (self.emit)(json!({
                    "type": "tool_execution_start",
                    "sessionId": handle,
                    "toolCallId": tool_call_id,
                    "toolName": tool_name,
                    "args": args,
                }));
            }
            AgentEvent::ToolExecutionUpdate {
                tool_call_id,
                tool_name,
                args,
                partial_result,
                ..
            } => {
                (self.emit)(json!({
                    "type": "tool_execution_update",
                    "sessionId": handle,
                    "toolCallId": tool_call_id,
                    "toolName": tool_name,
                    "args": args,
                    "partialResult": partial_result,
                }));
            }
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                tool_name,
                result,
                is_error,
                ..
            } => {
                (self.emit)(json!({
                    "type": "tool_execution_end",
                    "sessionId": handle,
                    "toolCallId": tool_call_id,
                    "toolName": tool_name,
                    "result": result,
                    "isError": is_error,
                }));
            }
            AgentEvent::AgentStart
            | AgentEvent::AgentEnd { .. }
            | AgentEvent::TurnStart
            | AgentEvent::TurnEnd { .. } => {}
        }
    }

    fn handle_abort(&self, id: Option<&str>, obj: &serde_json::Map<String, Value>) {
        let Some(handle) = obj.get("sessionId").and_then(Value::as_str) else {
            self.send_refused(id, "abort", "invalid_request", "abort requires sessionId");
            return;
        };
        let was_in_flight = {
            let guard = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(session) = guard.get(handle) else {
                self.send_refused(
                    id,
                    "abort",
                    "unknown_session",
                    &format!("session '{handle}' is not open"),
                );
                return;
            };
            session.agent.abort(None);
            session.in_flight
        };

        self.send_ok(id, "abort", json!({ "aborted": true }));
        if !was_in_flight {
            (self.emit)(json!({
                "type": "agent_settled",
                "sessionId": handle,
            }));
        }
    }

    fn handle_close_session(&self, id: Option<&str>, obj: &serde_json::Map<String, Value>) {
        let Some(handle) = obj.get("sessionId").and_then(Value::as_str) else {
            self.send_refused(
                id,
                "close_session",
                "invalid_request",
                "close_session requires sessionId",
            );
            return;
        };
        let removed = self
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(handle);
        let Some(session) = removed else {
            self.send_refused(
                id,
                "close_session",
                "unknown_session",
                &format!("session '{handle}' is not open"),
            );
            return;
        };
        // Detach event listener and abort active agent run BEFORE emitting `session_closed`
        // so no late events can leak after closure.
        session.agent.unsubscribe(&session.subscription);
        session.agent.abort(None);

        // Purge any pending UI or supervisor work waiters owned by this closing session.
        let ui_prefix = format!("ui-q-{handle}-");
        self.ui_pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|k, _| !k.starts_with(&ui_prefix));
        let work_prefix = format!("{}:", session.durable_id);
        self.work_pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|k, _| !k.starts_with(&work_prefix));

        self.send_ok(id, "close_session", json!({ "closed": true }));
        (self.emit)(json!({
            "type": "session_closed",
            "sessionId": handle,
            "reason": "client_closed",
        }));
    }

    fn handle_extension_request(&self, id: Option<&str>, obj: &serde_json::Map<String, Value>) {
        let Some(handle) = obj.get("sessionId").and_then(Value::as_str) else {
            self.send_refused(
                id,
                "extension_request",
                "invalid_request",
                "extension_request requires sessionId",
            );
            return;
        };
        let Some(name) = obj.get("name").and_then(Value::as_str) else {
            self.send_refused(
                id,
                "extension_request",
                "invalid_request",
                "extension_request requires string name",
            );
            return;
        };
        let data = obj.get("data").cloned().unwrap_or(Value::Null);

        let (durable_id, memory_denied) = {
            let guard = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(session) = guard.get(handle) else {
                self.send_refused(
                    id,
                    "extension_request",
                    "unknown_session",
                    &format!("session '{handle}' is not open"),
                );
                return;
            };
            (
                session.durable_id.clone(),
                session.context.get("memory_write").map(String::as_str) == Some("deny"),
            )
        };

        if name == SUPERVISOR_WORK_REPLY_REQUEST {
            match deliver_work_reply(&self.work_pending, data) {
                Ok(res) => self.send_ok(id, "extension_request", res),
                Err((code, msg)) => self.send_refused(id, "extension_request", &code, &msg),
            }
            return;
        }

        if matches!(name, "memory_receipts" | "memory_forget" | "memory_correct") {
            if memory_denied && name != "memory_receipts" {
                self.send_refused(
                    id,
                    "extension_request",
                    "memory_write_denied",
                    "session context prohibits memory mutations",
                );
                return;
            }
            match self.memory.handle_request(&durable_id, name, &data) {
                Ok(res) => self.send_ok(id, "extension_request", res),
                Err((code, msg)) => self.send_refused(id, "extension_request", &code, &msg),
            }
            return;
        }

        self.send_refused(
            id,
            "extension_request",
            "unsupported_extension_request",
            &format!("unsupported extension_request '{name}'"),
        );
    }

    fn handle_ui_response(&self, obj: &serde_json::Map<String, Value>) {
        let Some(req_id) = obj.get("id").and_then(Value::as_str) else {
            return;
        };
        let tx = self
            .ui_pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(req_id);
        if let Some(tx) = tx {
            let _ = tx.send(Value::Object(obj.clone()));
        }
    }

    fn make_state_publisher(
        &self,
        handle: &str,
        extra_sink: Option<StateSink>,
    ) -> CloudStatePublisher {
        let emit = self.emit.clone();
        let handle_owned = handle.to_owned();
        let sink: StateSink = Arc::new(move |payload: Value| {
            (emit)(json!({
                "type": "extension_event",
                "sessionId": handle_owned,
                "name": "ferryx.agent_state",
                "data": payload,
            }));
            if let Some(extra) = &extra_sink {
                extra(payload);
            }
        });
        CloudStatePublisher::new(handle, sink)
    }

    fn send_ok(&self, id: Option<&str>, command: &str, data: Value) {
        let mut resp = json!({
            "type": "response",
            "command": command,
            "success": true,
            "data": data,
        });
        if let Some(id) = id {
            resp["id"] = json!(id);
        }
        (self.emit)(resp);
    }

    fn send_refused(&self, id: Option<&str>, command: &str, code: &str, message: &str) {
        let mut resp = json!({
            "type": "response",
            "command": command,
            "success": false,
            "error": message,
            "code": code,
            "errorCode": code,
        });
        if let Some(id) = id {
            resp["id"] = json!(id);
        }
        (self.emit)(resp);
    }
}

fn stamp_session_model(wire_msg: &mut Value, provider: &str, model_id: &str) {
    if let Some(obj) = wire_msg.as_object_mut()
        && obj.get("role").and_then(Value::as_str) == Some("assistant")
    {
        obj.insert("provider".to_owned(), Value::String(provider.to_owned()));
        obj.insert("model".to_owned(), Value::String(model_id.to_owned()));
        if obj.get("stopReason").and_then(Value::as_str) == Some("stop") {
            let _ = StopReason::Stop;
        }
    }
}

fn resolve_runtime_model(provider: &str, model_id: &str, defaults: &ModelDefaults) -> Model {
    if let Ok(builtin) = maho_ai::compat::get_model(provider, model_id) {
        let mut builtin = builtin.clone();
        if provider == defaults.provider && !defaults.base_url.trim().is_empty() {
            builtin.base_url = defaults.base_url.clone();
        }
        return builtin;
    }
    Model {
        id: model_id.to_owned(),
        name: model_id.to_owned(),
        api: defaults.api.clone(),
        provider: provider.to_owned(),
        base_url: defaults.base_url.clone(),
        reasoning: true,
        default_thinking_level: None,
        thinking_level_map: None,
        input: vec![
            maho_ai::types::InputModality::Text,
            maho_ai::types::InputModality::Image,
        ],
        cost: maho_ai::types::ModelCost {
            unknown: None,
            effective_rates: None,
            input: 0.0,
            output: 0.0,
            cache_read: 0.0,
            cache_write: 0.0,
            tiers: None,
        },
        context_window: 200_000,
        max_tokens: 16_384,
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

fn extract_validated_session_context(
    raw: Option<&Value>,
) -> Result<BTreeMap<String, String>, String> {
    if let Some(err) = session_context_error(raw) {
        return Err(err);
    }
    let Some(obj) = raw.and_then(Value::as_object) else {
        return Ok(BTreeMap::new());
    };
    let mut map = BTreeMap::new();
    for (k, v) in obj {
        if let Some(val_str) = v.as_str() {
            if k == "tools_exclude" {
                let _ = parse_tools_exclude(val_str)?;
            }
            map.insert(k.clone(), val_str.to_owned());
        }
    }
    Ok(map)
}

/// Serves an `FxEngineHost` over async JSONL reader/writer streams on non-WASM hosts using
/// `maho-rpc-proto`'s `JsonlLineReader` and `serialize_json_line`.
#[cfg(not(target_arch = "wasm32"))]
pub async fn serve_jsonl_stream<R, W>(
    options: FxEngineOptions,
    mut reader: R,
    mut writer: W,
) -> std::io::Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    use maho_rpc_proto::jsonl::{JsonlLineReader, LineRecord, serialize_json_line};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::mpsc;

    let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
    let writer_task = tokio::spawn(async move {
        while let Some(record) = rx.recv().await {
            let line = serialize_json_line(&record)
                .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
            writer.write_all(line.as_bytes()).await?;
            writer.flush().await?;
        }
        Ok::<(), std::io::Error>(())
    });

    let host = FxEngineHost::new(
        Arc::new(move |val: Value| {
            let _ = tx.send(val);
        }),
        options,
    );

    let mut framer = JsonlLineReader::default();
    let mut buf = [0u8; 8192];
    loop {
        let count = reader.read(&mut buf).await?;
        if count == 0 {
            break;
        }
        for record in framer.push(&buf[..count]) {
            match record {
                LineRecord::Line(line) => host.ingest_line(&line),
                LineRecord::Oversized => host.send_refused(
                    None,
                    "unknown",
                    "record_too_large",
                    &format!(
                        "RPC line exceeds maximum of {MAX_RPC_LINE_CHARACTERS} UTF-16 code units"
                    ),
                ),
            }
        }
    }
    for record in framer.finish() {
        if let LineRecord::Line(line) = record {
            host.ingest_line(&line);
        }
    }
    drop(host);
    writer_task.await.map_err(std::io::Error::other)?
}
