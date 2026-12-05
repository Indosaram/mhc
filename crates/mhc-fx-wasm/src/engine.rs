//! Multi-session JSONL RPC host (`FxEngineHost`) for `wasm32-unknown-unknown` and native clouds.
//!
//! Speaks the exact wire protocol required by `ferryx-hub`'s `MhcSupervisor` (`get_protocol_info`
//! with `"mode": "multi"`, `set_client_info`, `open_session`, `prompt` with pre-turn
//! `disposition: "started"`, `abort`, `close_session`, `extension_request`, `extension_ui_response`)
//! plus `machine_op_v1` remote tool delegation to `mhc-hand`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use maho_ext_ferryx_agent_state::{CloudStatePublisher, StateSink};
use maho_rpc_proto::machine_op::wire::MACHINE_OP_CAPABILITY;
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::memory::OwnerMemoryLedger;
use crate::provider::{
    ChatMessage, ChatRole, HttpSseProvider, ModelConfig, ModelProvider, ToolDefinitionSpec,
};
use crate::tools::{
    JsonlRelayTransport, MachineOpTransport, OutboundEmitter, PendingReplies, RuntimeTool,
    SUPERVISOR_WORK_REPLY_REQUEST, SessionToolContext, build_session_tools, deliver_work_reply,
};

pub const SERVER_VERSION: &str = "mhc-fx-wasm/0.1.0";
pub const PROTOCOL_VERSION: u32 = 2;
const MAX_TOOL_STEPS: usize = 32;

const CONTEXT_MAX_KEYS: usize = 32;
const CONTEXT_MAX_VALUE_BYTES: usize = 16 * 1024;
const CONTEXT_MAX_TOTAL_BYTES: usize = 32 * 1024;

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
    pub provider: Option<Arc<dyn ModelProvider>>,
    pub state_sink: Option<StateSink>,
    pub hand_transport: Option<Arc<dyn MachineOpTransport>>,
    pub default_system_prompt: Option<String>,
}

struct LiveSession {
    durable_id: String,
    cwd: String,
    context: BTreeMap<String, String>,
    provider: String,
    model_id: String,
    publisher: CloudStatePublisher,
    active_abort: Option<watch::Sender<bool>>,
    in_flight: bool,
}

pub struct FxEngineHost {
    emit: OutboundEmitter,
    options: RwLock<FxEngineOptions>,
    client_capabilities: Mutex<HashSet<String>>,
    sessions: Mutex<HashMap<String, LiveSession>>,
    durable_transcripts: Mutex<HashMap<String, Vec<ChatMessage>>>,
    memory: OwnerMemoryLedger,
    work_pending: PendingReplies,
    ui_pending: PendingReplies,
    relay_pending: PendingReplies,
    default_relay: Arc<dyn MachineOpTransport>,
    next_handle: AtomicU64,
}

impl FxEngineHost {
    pub fn new(emit: OutboundEmitter, mut options: FxEngineOptions) -> Arc<Self> {
        let relay_pending: PendingReplies = Arc::default();
        let default_relay: Arc<dyn MachineOpTransport> =
            Arc::new(JsonlRelayTransport::new(emit.clone(), relay_pending.clone()));
        if options.hand_transport.is_none() {
            options.hand_transport = Some(default_relay.clone());
        }
        let mut initial_caps = HashSet::new();
        initial_caps.insert("extension_events".to_owned());

        Arc::new(Self {
            emit,
            options: RwLock::new(options),
            client_capabilities: Mutex::new(initial_caps),
            sessions: Mutex::new(HashMap::new()),
            durable_transcripts: Mutex::new(HashMap::new()),
            memory: OwnerMemoryLedger::new(),
            work_pending: Arc::default(),
            ui_pending: Arc::default(),
            relay_pending,
            default_relay,
            next_handle: AtomicU64::new(0),
        })
    }

    pub fn update_model_defaults(&self, defaults: ModelDefaults) {
        let mut opts = self
            .options
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        opts.model_defaults = defaults;
    }

    /// Ingests a single raw JSONL line from the hub or relay peer.
    pub fn ingest_line(self: &Arc<Self>, line: &str) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return;
        }
        let Ok(record) = serde_json::from_str::<Value>(trimmed) else {
            return;
        };
        self.ingest_record(record);
    }

    /// Dispatches one parsed JSONL command/response object.
    pub fn ingest_record(self: &Arc<Self>, record: Value) {
        let Some(obj) = record.as_object() else {
            return;
        };
        let id = obj.get("id").and_then(Value::as_str).map(str::to_owned);
        let Some(kind) = obj.get("type").and_then(Value::as_str) else {
            if let Some(id) = id {
                self.send_refused(Some(&id), "unknown", "invalid_request", "missing string type");
            }
            return;
        };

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

    fn handle_open_session(&self, id: Option<&str>, obj: &serde_json::Map<String, Value>) {
        let context = match parse_session_context(obj.get("context")) {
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

        self.durable_transcripts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(durable_id.clone())
            .or_default();

        let publisher = self.make_state_publisher(&handle, opts.state_sink);
        publisher.session_started(Some(&durable_id));

        let session = LiveSession {
            durable_id: durable_id.clone(),
            cwd,
            context,
            provider,
            model_id,
            publisher,
            active_abort: None,
            in_flight: false,
        };
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(handle.clone(), session);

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

        let (abort_tx, abort_rx) = watch::channel(false);

        let (durable_id, cwd, session_context, provider, model_id, publisher) = {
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
                self.send_refused(
                    id,
                    "prompt",
                    "session_busy",
                    "a turn is already running on this session",
                );
                return;
            }
            session.in_flight = true;
            session.active_abort = Some(abort_tx);
            (
                session.durable_id.clone(),
                session.cwd.clone(),
                session.context.clone(),
                session.provider.clone(),
                session.model_id.clone(),
                session.publisher.clone(),
            )
        };

        // Emit `disposition: "started"` BEFORE spawning turn events so `fxReceivedAt` ordering
        // places every turn event strictly after the prompt acceptance response.
        self.send_ok(id, "prompt", json!({ "disposition": "started" }));

        let mut history = self
            .durable_transcripts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&durable_id)
            .cloned()
            .unwrap_or_default();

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

        let tool_ctx = SessionToolContext {
            handle: handle.to_owned(),
            durable_id: durable_id.clone(),
            cwd,
            session_context: session_context.clone(),
            emit: self.emit.clone(),
            work_pending: self.work_pending.clone(),
            ui_pending: self.ui_pending.clone(),
            hand_transport: opts
                .hand_transport
                .clone()
                .or_else(|| Some(self.default_relay.clone())),
            state_publisher: publisher.clone(),
            client_allows_extension_events: ext_events,
        };
        let tools = build_session_tools(&tool_ctx);

        let model_cfg = ModelConfig {
            provider: provider.clone(),
            model_id: model_id.clone(),
            api: opts.model_defaults.api.clone(),
            base_url: opts.model_defaults.base_url.clone(),
            api_key: opts.model_defaults.api_key.clone(),
        };
        let llm: Arc<dyn ModelProvider> = opts
            .provider
            .unwrap_or_else(|| Arc::new(HttpSseProvider));

        let mut system_prompt = opts
            .default_system_prompt
            .unwrap_or_else(|| "You are an mhc cloud/WASM session runtime.".to_owned());
        if let Some(role) = session_context.get("ferryx_role") {
            system_prompt.push_str(&format!("\nActive role: {role}."));
        }
        if let Some(recovery) = session_context.get("recovery_summary") {
            system_prompt.push_str(&format!("\nRecovery summary:\n{recovery}"));
        }

        let raw_user_text = message_text.to_owned();
        history.push(ChatMessage {
            role: ChatRole::User,
            content: raw_user_text.clone(),
            tool_calls: Vec::new(),
            tool_call_id: None,
        });

        let handle_owned = handle.to_owned();
        let host = self.clone();

        spawn_task(async move {
            publisher.turn_started(Some(&durable_id));

            let loop_res = run_tool_loop(
                llm,
                model_cfg,
                system_prompt,
                &mut history,
                &tools,
                &host.emit,
                &handle_owned,
                abort_rx,
            )
            .await;

            match loop_res {
                Ok(()) => {
                    let memory_allowed =
                        session_context.get("memory_write").map(String::as_str) != Some("deny");
                    if memory_allowed {
                        host.memory.record_ingest(&durable_id, &raw_user_text);
                    }
                    host.durable_transcripts
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(durable_id.clone(), history);
                }
                Err((stop_reason, err_msg)) => {
                    (host.emit)(json!({
                        "type": "message_end",
                        "sessionId": handle_owned,
                        "message": {
                            "role": "assistant",
                            "provider": provider,
                            "model": model_id,
                            "stopReason": stop_reason,
                            "errorMessage": err_msg,
                            "content": [],
                        }
                    }));
                }
            }

            {
                let mut guard = host
                    .sessions
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if let Some(live) = guard.get_mut(&handle_owned) {
                    live.in_flight = false;
                    live.active_abort = None;
                }
            }

            publisher.turn_settled(Some(&durable_id));
            (host.emit)(json!({
                "type": "agent_settled",
                "sessionId": handle_owned,
            }));
        });
    }

    fn handle_abort(&self, id: Option<&str>, obj: &serde_json::Map<String, Value>) {
        let Some(handle) = obj.get("sessionId").and_then(Value::as_str) else {
            if id.is_some() {
                self.send_refused(id, "abort", "invalid_request", "abort requires sessionId");
            }
            return;
        };
        let (was_in_flight, abort_tx) = {
            let mut guard = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
            match guard.get_mut(handle) {
                Some(session) => (session.in_flight, session.active_abort.take()),
                None => {
                    if id.is_some() {
                        self.send_refused(
                            id,
                            "abort",
                            "unknown_session",
                            &format!("session '{handle}' is not open"),
                        );
                    }
                    return;
                }
            }
        };
        if let Some(tx) = abort_tx {
            let _ = tx.send(true);
        }
        if id.is_some() {
            self.send_ok(id, "abort", json!({ "aborted": true }));
        }
        if !was_in_flight {
            (self.emit)(json!({
                "type": "agent_settled",
                "sessionId": handle,
            }));
        }
    }

    fn handle_close_session(&self, id: Option<&str>, obj: &serde_json::Map<String, Value>) {
        let Some(handle) = obj.get("sessionId").and_then(Value::as_str) else {
            if id.is_some() {
                self.send_refused(
                    id,
                    "close_session",
                    "invalid_request",
                    "close_session requires sessionId",
                );
            }
            return;
        };
        let removed = self
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(handle);
        if let Some(mut session) = removed
            && let Some(tx) = session.active_abort.take()
        {
            let _ = tx.send(true);
        }
        if id.is_some() {
            self.send_ok(id, "close_session", json!({ "closed": true }));
        }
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
                "extension_request requires name",
            );
            return;
        };
        let data = obj.get("data").cloned().unwrap_or(Value::Null);

        let memory_denied = {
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
            session.context.get("memory_write").map(String::as_str) == Some("deny")
        };

        if name == SUPERVISOR_WORK_REPLY_REQUEST {
            match deliver_work_reply(&self.work_pending, data) {
                Ok(val) => self.send_ok(id, "extension_request", val),
                Err((code, msg)) => self.send_refused(id, "extension_request", &code, &msg),
            }
            return;
        }

        if matches!(name, "memory_receipts" | "memory_forget" | "memory_correct") {
            if memory_denied {
                self.send_refused(
                    id,
                    "extension_request",
                    "memory_write_denied",
                    "owner memory requests are denied on memory_write=deny sessions",
                );
                return;
            }
            match self.memory.handle_request(name, &data) {
                Ok(val) => self.send_ok(id, "extension_request", val),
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
        let sender = self
            .ui_pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(req_id);
        if let Some(sender) = sender {
            let _ = sender.send(Value::Object(obj.clone()));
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
            if let Some(extra) = &extra_sink {
                extra(payload.clone());
            }
            emit(json!({
                "type": "extension_event",
                "name": "ferryx.agent_state",
                "sessionId": handle_owned,
                "data": payload,
            }));
        });
        CloudStatePublisher::new(handle, sink)
    }

    fn send_ok(&self, id: Option<&str>, command: &str, data: Value) {
        (self.emit)(json!({
            "id": id,
            "type": "response",
            "command": command,
            "success": true,
            "data": data,
        }));
    }

    fn send_refused(&self, id: Option<&str>, command: &str, code: &str, message: &str) {
        (self.emit)(json!({
            "id": id,
            "type": "response",
            "command": command,
            "success": false,
            "error": message,
            "errorCode": code,
            "code": code,
        }));
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_tool_loop(
    llm: Arc<dyn ModelProvider>,
    model_cfg: ModelConfig,
    system_prompt: String,
    history: &mut Vec<ChatMessage>,
    tools: &[RuntimeTool],
    emit: &OutboundEmitter,
    session_handle: &str,
    mut abort_rx: watch::Receiver<bool>,
) -> Result<(), (&'static str, String)> {
    let tool_specs: Vec<ToolDefinitionSpec> = tools.iter().map(|t| t.spec.clone()).collect();

    for _step in 0..MAX_TOOL_STEPS {
        if *abort_rx.borrow() {
            return Err(("aborted", "turn aborted".to_owned()));
        }

        let turn_res = tokio::select! {
            res = llm.complete_turn(
                model_cfg.clone(),
                system_prompt.clone(),
                history.clone(),
                tool_specs.clone(),
            ) => res,
            _ = abort_rx.wait_for(|aborted| *aborted) => {
                return Err(("aborted", "turn aborted".to_owned()));
            }
        };

        let turn = turn_res.map_err(|err| ("error", err))?;
        let has_tools = !turn.tool_calls.is_empty();
        let stop_reason = if has_tools { "toolUse" } else { "stop" };

        let mut content_blocks = Vec::new();
        if !turn.text.is_empty() {
            content_blocks.push(json!({ "type": "text", "text": turn.text }));
        }
        for tc in &turn.tool_calls {
            content_blocks.push(json!({
                "type": "toolCall",
                "id": tc.id,
                "name": tc.name,
                "arguments": tc.arguments,
            }));
        }

        emit(json!({
            "type": "message_end",
            "sessionId": session_handle,
            "message": {
                "role": "assistant",
                "provider": model_cfg.provider,
                "model": model_cfg.model_id,
                "stopReason": stop_reason,
                "usage": {
                    "input": turn.usage.input,
                    "output": turn.usage.output,
                },
                "content": content_blocks,
            }
        }));

        history.push(ChatMessage {
            role: ChatRole::Assistant,
            content: turn.text,
            tool_calls: turn.tool_calls.clone(),
            tool_call_id: None,
        });

        if !has_tools {
            return Ok(());
        }

        for tc in turn.tool_calls {
            let outcome = match tools.iter().find(|rt| rt.spec.name == tc.name) {
                Some(rt) => (rt.execute)(tc.id.clone(), tc.arguments.clone(), abort_rx.clone()).await,
                None => crate::tools::ToolOutcome {
                    text: format!("unknown_tool: '{}' is not available in this session", tc.name),
                    is_error: true,
                },
            };
            if *abort_rx.borrow() {
                return Err(("aborted", "turn aborted".to_owned()));
            }
            emit(json!({
                "type": "tool_execution_end",
                "sessionId": session_handle,
                "toolCallId": tc.id,
                "toolName": tc.name,
                "isError": outcome.is_error,
                "result": outcome.text,
            }));
            history.push(ChatMessage {
                role: ChatRole::Tool,
                content: outcome.text,
                tool_calls: Vec::new(),
                tool_call_id: Some(tc.id),
            });
        }
    }

    Err(("error", "exceeded maximum tool-call steps".to_owned()))
}

fn parse_session_context(raw: Option<&Value>) -> Result<BTreeMap<String, String>, String> {
    let Some(raw) = raw else {
        return Ok(BTreeMap::new());
    };
    if raw.is_null() {
        return Ok(BTreeMap::new());
    }
    let Some(map) = raw.as_object() else {
        return Err("context must be a string-to-string map".to_owned());
    };
    if map.len() > CONTEXT_MAX_KEYS {
        return Err(format!("context exceeds {CONTEXT_MAX_KEYS} keys"));
    }
    let mut total_bytes = 0usize;
    let mut out = BTreeMap::new();
    for (k, v) in map {
        let Some(text) = v.as_str() else {
            return Err(format!("context key '{k}' must have a string value"));
        };
        if text.len() > CONTEXT_MAX_VALUE_BYTES {
            return Err(format!(
                "context key '{k}' exceeds {CONTEXT_MAX_VALUE_BYTES} bytes"
            ));
        }
        total_bytes = total_bytes.saturating_add(k.len()).saturating_add(text.len());
        if total_bytes > CONTEXT_MAX_TOTAL_BYTES {
            return Err(format!(
                "context exceeds {CONTEXT_MAX_TOTAL_BYTES} total bytes"
            ));
        }
        out.insert(k.clone(), text.to_owned());
    }
    Ok(out)
}

#[cfg(target_arch = "wasm32")]
fn spawn_task<F>(future: F)
where
    F: Future<Output = ()> + 'static,
{
    wasm_bindgen_futures::spawn_local(future);
}

#[cfg(not(target_arch = "wasm32"))]
fn spawn_task<F>(future: F)
where
    F: Future<Output = ()> + Send + 'static,
{
    tokio::spawn(future);
}

/// Serves an `FxEngineHost` over any async JSONL byte stream on native hosts.
#[cfg(not(target_arch = "wasm32"))]
pub async fn serve_jsonl_stream<R, W>(
    options: FxEngineOptions,
    reader: R,
    mut writer: W,
) -> std::io::Result<()>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let emit: OutboundEmitter = Arc::new(move |val: Value| {
        let _ = tx.send(val);
    });
    let host = FxEngineHost::new(emit, options);

    let writer_task = tokio::spawn(async move {
        while let Some(record) = rx.recv().await {
            let mut line = record.to_string();
            line.push('\n');
            if writer.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            if writer.flush().await.is_err() {
                break;
            }
        }
        let _ = writer.shutdown().await;
    });

    let mut lines = BufReader::new(reader).lines();
    while let Some(line) = lines.next_line().await? {
        host.ingest_line(&line);
    }
    drop(host);
    let _ = writer_task.await;
    Ok(())
}
