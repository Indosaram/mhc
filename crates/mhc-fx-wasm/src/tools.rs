//! WASM-safe tool registry for `mhc-fx-wasm`:
//! 1. Typed `supervisor_work_tools` (`supervisor_submit_work`, `supervisor_work_status`)
//! 2. Remote `machine_op_v1` hand bridge (`read`, `write`, `edit`, `bash`)
//! 3. `ask_user_question` wired to `CloudStatePublisher` (`blocked` -> `working`)

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use maho_ext_ferryx_agent_state::CloudStatePublisher;
use maho_rpc_proto::machine_op::wire::{MachineOpRequest, OpOutcome, OpScope, OpState};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::sync::{oneshot, watch};

use crate::provider::{BoxFuture, ToolDefinitionSpec};

pub const SUPERVISOR_SUBMIT_WORK_TOOL: &str = "supervisor_submit_work";
pub const SUPERVISOR_WORK_STATUS_TOOL: &str = "supervisor_work_status";
pub const SUPERVISOR_WORK_REQUEST_EVENT: &str = "supervisor.work_request";
pub const SUPERVISOR_WORK_REPLY_REQUEST: &str = "supervisor.work_reply";

/// Effect tools withheld whenever `memory_write = "deny"` or `effect_tools = "deny"`.
pub const EFFECT_TOOL_NAMES: [&str; 7] = [
    "bash",
    "edit",
    "write",
    "apply_patch",
    "eval",
    "computer",
    "generate_image",
];

const MAX_TITLE_CHARS: usize = 200;
const MAX_REQUIREMENTS: usize = 20;
const MAX_REQUIREMENT_CHARS: usize = 4_000;
const MAX_GOAL_ID_CHARS: usize = 128;

pub type OutboundEmitter = Arc<dyn Fn(Value) + Send + Sync>;
pub type PendingReplies = Arc<Mutex<BTreeMap<String, oneshot::Sender<Value>>>>;

#[derive(Clone, Debug)]
pub struct ToolOutcome {
    pub text: String,
    pub is_error: bool,
}

pub type ToolExecuteFn = Arc<
    dyn Fn(String, Value, watch::Receiver<bool>) -> BoxFuture<'static, ToolOutcome> + Send + Sync,
>;

#[derive(Clone)]
pub struct RuntimeTool {
    pub spec: ToolDefinitionSpec,
    pub execute: ToolExecuteFn,
}

/// Transport from the WASM/cloud brain to a remote `mhc-hand` sandbox executor.
pub trait MachineOpTransport: Send + Sync {
    fn execute(&self, request: MachineOpRequest) -> BoxFuture<'static, OpOutcome>;
}

/// Multiplexes `machine_op_v1` requests directly onto the engine's outbound JSONL stream
/// and resolves them when the corresponding `"type": "response", "command": "machine_op"` arrives.
pub struct JsonlRelayTransport {
    emit: OutboundEmitter,
    pending: PendingReplies,
    seq: AtomicU64,
}

impl JsonlRelayTransport {
    pub fn new(emit: OutboundEmitter, pending: PendingReplies) -> Self {
        Self {
            emit,
            pending,
            seq: AtomicU64::new(0),
        }
    }
}

impl MachineOpTransport for JsonlRelayTransport {
    fn execute(&self, request: MachineOpRequest) -> BoxFuture<'static, OpOutcome> {
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let rpc_id = format!("wasm-mop-{seq}");
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(rpc_id.clone(), tx);

        let mut wire = json!({
            "id": rpc_id,
            "type": "machine_op",
            "op": request.op,
            "args": request.args,
            "op_id": request.op_id,
            "scope": {
                "root": request.scope.root,
                "confined": request.scope.confined,
            },
            "sender": request.sender,
            "cross_owner": request.cross_owner,
        });
        if let Some(deadline) = request.deadline_ms {
            wire["deadline_ms"] = json!(deadline);
        }
        if !request.env_overlay.is_empty() {
            wire["env_overlay"] = json!(request.env_overlay);
        }
        (self.emit)(wire);

        let pending = self.pending.clone();
        Box::pin(async move {
            match rx.await {
                Ok(resp) => {
                    if resp.get("success") == Some(&Value::Bool(true))
                        && let Some(data) = resp.get("data")
                        && let Ok(outcome) = serde_json::from_value::<OpOutcome>(data.clone())
                    {
                        return outcome;
                    }
                    let msg = resp
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("remote machine_op failed");
                    let code = resp
                        .get("code")
                        .or_else(|| resp.get("errorCode"))
                        .and_then(Value::as_str)
                        .unwrap_or("machine_op_failed");
                    OpOutcome::failed(code, msg)
                }
                Err(_) => {
                    pending
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(&rpc_id);
                    OpOutcome::failed(
                        "transport_closed",
                        "machine_op relay channel closed before response",
                    )
                }
            }
        })
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum WorkerKind {
    Mhc,
    Pty,
    Any,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SubmitWorkParams {
    title: String,
    requirements: Vec<String>,
    #[serde(default)]
    worker: Option<WorkerKind>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkStatusParams {
    #[serde(default)]
    goal_id: Option<String>,
}

fn bounded_text(field: &str, value: &str, max: usize) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(format!("{field} must not be empty"));
    }
    if trimmed.chars().count() > max {
        return Err(format!("{field} exceeds {max} characters"));
    }
    Ok(trimmed.to_owned())
}

fn validate_submit_payload(params: Value) -> Result<Value, String> {
    let parsed: SubmitWorkParams =
        serde_json::from_value(params).map_err(|err| err.to_string())?;
    if parsed.requirements.is_empty() || parsed.requirements.len() > MAX_REQUIREMENTS {
        return Err(format!(
            "requirements must list 1 to {MAX_REQUIREMENTS} items"
        ));
    }
    let requirements = parsed
        .requirements
        .iter()
        .map(|item| bounded_text("requirement", item, MAX_REQUIREMENT_CHARS))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(json!({
        "title": bounded_text("title", &parsed.title, MAX_TITLE_CHARS)?,
        "requirements": requirements,
        "worker": parsed.worker.unwrap_or(WorkerKind::Any),
    }))
}

fn validate_status_payload(params: Value) -> Result<Value, String> {
    let parsed: WorkStatusParams =
        serde_json::from_value(params).map_err(|err| err.to_string())?;
    let goal_id = parsed
        .goal_id
        .map(|goal| {
            let goal = bounded_text("goal_id", &goal, MAX_GOAL_ID_CHARS)?;
            if goal
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
            {
                Ok(goal)
            } else {
                Err("goal_id must be an identifier".to_owned())
            }
        })
        .transpose()?;
    Ok(json!({ "goalId": goal_id }))
}

pub fn deliver_work_reply(
    pending: &PendingReplies,
    data: Value,
) -> Result<Value, (String, String)> {
    let request_id = data
        .get("requestId")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            (
                "supervisor_work_reply_invalid".to_owned(),
                "supervisor.work_reply requires a string requestId".to_owned(),
            )
        })?
        .to_owned();
    if !data.get("ok").is_some_and(Value::is_boolean) {
        return Err((
            "supervisor_work_reply_invalid".to_owned(),
            "supervisor.work_reply requires a boolean ok".to_owned(),
        ));
    }
    let sender = pending
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&request_id)
        .ok_or_else(|| {
            (
                "supervisor_work_reply_invalid".to_owned(),
                format!("no pending supervisor work request {request_id}"),
            )
        })?;
    sender.send(data).map_err(|_| {
        (
            "supervisor_work_reply_invalid".to_owned(),
            "the supervisor work call already ended".to_owned(),
        )
    })?;
    Ok(json!({ "delivered": true }))
}

fn err_outcome(msg: impl Into<String>) -> ToolOutcome {
    ToolOutcome {
        text: msg.into(),
        is_error: true,
    }
}

fn ok_outcome(msg: impl Into<String>) -> ToolOutcome {
    ToolOutcome {
        text: msg.into(),
        is_error: false,
    }
}

pub struct SessionToolContext {
    pub handle: String,
    pub durable_id: String,
    pub cwd: String,
    pub session_context: BTreeMap<String, String>,
    pub emit: OutboundEmitter,
    pub work_pending: PendingReplies,
    pub ui_pending: PendingReplies,
    pub hand_transport: Option<Arc<dyn MachineOpTransport>>,
    pub state_publisher: CloudStatePublisher,
    pub client_allows_extension_events: bool,
}

/// Computes the exact set of excluded tool names from `tools_exclude`, `memory_write`, and `effect_tools`.
pub fn compute_excluded_tools(session_context: &BTreeMap<String, String>) -> HashSet<String> {
    let mut excluded = HashSet::new();
    if let Some(list) = session_context.get("tools_exclude") {
        for item in list.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            excluded.insert(item.to_owned());
        }
    }
    let deny_effects = session_context.get("memory_write").map(String::as_str) == Some("deny")
        || session_context.get("effect_tools").map(String::as_str) == Some("deny");
    if deny_effects {
        for effect in EFFECT_TOOL_NAMES {
            excluded.insert(effect.to_owned());
        }
    }
    excluded
}

pub fn build_session_tools(ctx: &SessionToolContext) -> Vec<RuntimeTool> {
    let excluded = compute_excluded_tools(&ctx.session_context);
    let mut tools = Vec::new();
    let counter = Arc::new(AtomicU64::new(0));

    if ctx.session_context.get("supervisor_tools").map(String::as_str) == Some("work") {
        if !excluded.contains(SUPERVISOR_SUBMIT_WORK_TOOL) {
            tools.push(make_work_tool(
                SUPERVISOR_SUBMIT_WORK_TOOL,
                "submit",
                "Submit an execution request to the supervisor hub. Returns the hub's persisted admission receipt.",
                json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["title", "requirements"],
                    "properties": {
                        "title": { "type": "string", "maxLength": MAX_TITLE_CHARS },
                        "requirements": {
                            "type": "array",
                            "minItems": 1,
                            "maxItems": MAX_REQUIREMENTS,
                            "items": { "type": "string", "maxLength": MAX_REQUIREMENT_CHARS }
                        },
                        "worker": { "type": "string", "enum": ["mhc", "pty", "any"] }
                    }
                }),
                validate_submit_payload,
                ctx,
                counter.clone(),
            ));
        }
        if !excluded.contains(SUPERVISOR_WORK_STATUS_TOOL) {
            tools.push(make_work_tool(
                SUPERVISOR_WORK_STATUS_TOOL,
                "status",
                "Read the supervisor hub's current state of admitted work in this conversation's scope, or of one goal.",
                json!({
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "goal_id": { "type": "string", "maxLength": MAX_GOAL_ID_CHARS }
                    }
                }),
                validate_status_payload,
                ctx,
                counter.clone(),
            ));
        }
    }

    if let Some(transport) = &ctx.hand_transport {
        let scope_root = if ctx.cwd.starts_with('/') {
            ctx.cwd.clone()
        } else {
            "/workspace".to_owned()
        };
        let remote_specs: [(&str, &str, &str, Value); 4] = [
            (
                "read",
                "fs.read",
                "Read UTF-8 file lines inside the confined workspace.",
                json!({
                    "type": "object",
                    "required": ["path"],
                    "properties": {
                        "path": { "type": "string" },
                        "offset": { "type": "integer", "minimum": 1 },
                        "limit": { "type": "integer", "minimum": 1 }
                    }
                }),
            ),
            (
                "write",
                "fs.write",
                "Create or overwrite a UTF-8 file inside the confined workspace.",
                json!({
                    "type": "object",
                    "required": ["path", "content"],
                    "properties": {
                        "path": { "type": "string" },
                        "content": { "type": "string" }
                    }
                }),
            ),
            (
                "edit",
                "fs.edit",
                "Replace exact text in a UTF-8 file inside the confined workspace.",
                json!({
                    "type": "object",
                    "required": ["path", "oldText", "newText"],
                    "properties": {
                        "path": { "type": "string" },
                        "oldText": { "type": "string" },
                        "newText": { "type": "string" },
                        "replaceAll": { "type": "boolean" }
                    }
                }),
            ),
            (
                "bash",
                "bash.exec",
                "Run a non-interactive bash command inside the remote sandbox executor.",
                json!({
                    "type": "object",
                    "required": ["command"],
                    "properties": {
                        "command": { "type": "string" },
                        "cwd": { "type": "string" }
                    }
                }),
            ),
        ];

        for (tool_name, op_name, desc, schema) in remote_specs {
            if excluded.contains(tool_name) {
                continue;
            }
            tools.push(make_remote_hand_tool(
                tool_name,
                op_name,
                desc,
                schema,
                transport.clone(),
                ctx.durable_id.clone(),
                scope_root.clone(),
                counter.clone(),
            ));
        }
    }

    if !excluded.contains("ask_user_question") {
        tools.push(make_ask_user_tool(ctx, counter));
    }

    tools
}

fn make_work_tool(
    name: &'static str,
    action: &'static str,
    description: &'static str,
    parameters: Value,
    validator: fn(Value) -> Result<Value, String>,
    ctx: &SessionToolContext,
    counter: Arc<AtomicU64>,
) -> RuntimeTool {
    let handle = ctx.handle.clone();
    let durable_id = ctx.durable_id.clone();
    let emit = ctx.emit.clone();
    let pending = ctx.work_pending.clone();
    let extension_events_enabled = ctx.client_allows_extension_events;

    let execute: ToolExecuteFn = Arc::new(move |_call_id, params, mut abort_rx| {
        let handle = handle.clone();
        let durable_id = durable_id.clone();
        let emit = emit.clone();
        let pending = pending.clone();
        let counter = counter.clone();

        Box::pin(async move {
            if !extension_events_enabled {
                return err_outcome(
                    "supervisor_work_unavailable: client did not negotiate extension_events",
                );
            }
            let payload = match validator(params) {
                Ok(p) => p,
                Err(err) => return err_outcome(format!("supervisor_work_invalid: {err}")),
            };
            if *abort_rx.borrow() {
                return err_outcome("aborted");
            }
            let seq = counter.fetch_add(1, Ordering::SeqCst) + 1;
            let request_id = format!("{durable_id}:{action}:{seq}");
            let (tx, rx) = oneshot::channel();
            pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(request_id.clone(), tx);

            emit(json!({
                "type": "extension_event",
                "name": SUPERVISOR_WORK_REQUEST_EVENT,
                "sessionId": handle,
                "data": {
                    "requestId": request_id,
                    "sessionId": durable_id,
                    "action": action,
                    "payload": payload,
                }
            }));

            let reply = tokio::select! {
                res = rx => res,
                _ = abort_rx.wait_for(|aborted| *aborted) => {
                    pending.lock().unwrap_or_else(PoisonError::into_inner).remove(&request_id);
                    return err_outcome("aborted");
                }
            };

            let Ok(reply) = reply else {
                return err_outcome("supervisor_work_unavailable: the hub reply channel closed");
            };
            if reply.get("ok") == Some(&Value::Bool(true)) {
                let result = reply.get("result").cloned().unwrap_or(Value::Null);
                ok_outcome(result.to_string())
            } else {
                let code = reply["error"]["code"].as_str().unwrap_or("rejected");
                let message = reply["error"]["message"]
                    .as_str()
                    .unwrap_or("the hub rejected the request");
                err_outcome(format!("supervisor_work_rejected: {code}: {message}"))
            }
        })
    });

    RuntimeTool {
        spec: ToolDefinitionSpec {
            name: name.to_owned(),
            description: description.to_owned(),
            parameters,
        },
        execute,
    }
}

#[allow(clippy::too_many_arguments)]
fn make_remote_hand_tool(
    tool_name: &'static str,
    op_name: &'static str,
    description: &'static str,
    parameters: Value,
    transport: Arc<dyn MachineOpTransport>,
    sender: String,
    scope_root: String,
    counter: Arc<AtomicU64>,
) -> RuntimeTool {
    let execute: ToolExecuteFn = Arc::new(move |call_id, params, mut abort_rx| {
        let transport = transport.clone();
        let sender = sender.clone();
        let scope_root = scope_root.clone();
        let counter = counter.clone();

        Box::pin(async move {
            if *abort_rx.borrow() {
                return err_outcome("aborted");
            }
            let args: Map<String, Value> = match params.as_object() {
                Some(map) => map.clone(),
                None => return err_outcome("tool arguments must be a JSON object"),
            };
            let seq = counter.fetch_add(1, Ordering::SeqCst) + 1;
            let op_id = format!("{sender}:{call_id}:{seq}");
            let request = MachineOpRequest {
                op: op_name.to_owned(),
                args,
                op_id,
                deadline_ms: None,
                scope: OpScope {
                    root: scope_root,
                    confined: true,
                },
                sender,
                env_overlay: BTreeMap::new(),
                cross_owner: false,
            };

            let outcome = tokio::select! {
                out = transport.execute(request) => out,
                _ = abort_rx.wait_for(|aborted| *aborted) => {
                    return err_outcome("aborted");
                }
            };

            match outcome.state {
                OpState::Applied => {
                    let body = outcome
                        .response
                        .map(Value::Object)
                        .unwrap_or_else(|| json!({ "ok": true }));
                    let text = if op_name == "fs.read" {
                        body.get("content")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .unwrap_or_else(|| body.to_string())
                    } else if op_name == "bash.exec" {
                        let out = body.get("stdout").and_then(Value::as_str).unwrap_or("");
                        let err = body.get("stderr").and_then(Value::as_str).unwrap_or("");
                        let code = body.get("exitCode").and_then(Value::as_i64).unwrap_or(0);
                        if err.is_empty() && code == 0 {
                            out.to_owned()
                        } else {
                            format!("exitCode={code}\nstdout:\n{out}\nstderr:\n{err}")
                        }
                    } else {
                        body.to_string()
                    };
                    ok_outcome(text)
                }
                state => {
                    let err_info = outcome
                        .error
                        .map(|e| format!("{}: {}", e.code, e.message))
                        .unwrap_or_else(|| format!("remote op ended in {state:?}"));
                    err_outcome(err_info)
                }
            }
        })
    });

    RuntimeTool {
        spec: ToolDefinitionSpec {
            name: tool_name.to_owned(),
            description: description.to_owned(),
            parameters,
        },
        execute,
    }
}

fn make_ask_user_tool(ctx: &SessionToolContext, counter: Arc<AtomicU64>) -> RuntimeTool {
    let handle = ctx.handle.clone();
    let emit = ctx.emit.clone();
    let ui_pending = ctx.ui_pending.clone();
    let publisher = ctx.state_publisher.clone();

    let execute: ToolExecuteFn = Arc::new(move |_call_id, params, mut abort_rx| {
        let handle = handle.clone();
        let emit = emit.clone();
        let ui_pending = ui_pending.clone();
        let publisher = publisher.clone();
        let counter = counter.clone();

        Box::pin(async move {
            let question = params
                .get("question")
                .and_then(Value::as_str)
                .unwrap_or("Clarification requested");
            let seq = counter.fetch_add(1, Ordering::SeqCst) + 1;
            let req_id = format!("ui-q-{handle}-{seq}");
            let (tx, rx) = oneshot::channel();
            ui_pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(req_id.clone(), tx);

            publisher.question_asked(&req_id, question);

            emit(json!({
                "type": "extension_ui_request",
                "id": req_id,
                "sessionId": handle,
                "method": "question",
                "question": question,
            }));

            let reply = tokio::select! {
                res = rx => res,
                _ = abort_rx.wait_for(|aborted| *aborted) => {
                    ui_pending.lock().unwrap_or_else(PoisonError::into_inner).remove(&req_id);
                    publisher.question_resolved(&req_id);
                    return err_outcome("aborted");
                }
            };

            publisher.question_resolved(&req_id);

            match reply {
                Ok(resp) => {
                    if resp.get("cancelled") == Some(&Value::Bool(true)) {
                        err_outcome("question cancelled by host")
                    } else {
                        let answer = resp
                            .get("value")
                            .or_else(|| resp.get("answer"))
                            .cloned()
                            .unwrap_or_else(|| json!("acknowledged"));
                        let text = answer
                            .as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| answer.to_string());
                        ok_outcome(text)
                    }
                }
                Err(_) => err_outcome("UI response channel closed"),
            }
        })
    });

    RuntimeTool {
        spec: ToolDefinitionSpec {
            name: "ask_user_question".to_owned(),
            description: "Ask the owner a bounded clarifying question and pause until answered."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "required": ["question"],
                "properties": {
                    "question": { "type": "string" }
                }
            }),
        },
        execute,
    }
}
