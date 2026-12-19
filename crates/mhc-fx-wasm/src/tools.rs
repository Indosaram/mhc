//! WASM-safe `maho-agent` tool registry for `mhc-fx-wasm`:
//! 1. Typed `supervisor_work_tools` (`supervisor_submit_work`, `supervisor_work_status`)
//! 2. Remote `machine_op_v1` hand bridge (`read`, `write`, `edit`, `bash`) with automatic
//!    `machine_op_cancel` emission and `relay_pending` cleanup on abort/drop
//! 3. `ask_user_question` wired to `CloudStatePublisher` (`blocked` -> `working`)

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use maho_agent::{AgentTool, AgentToolExecute, AgentToolResult, ToolExecutionMode};
use maho_ai::types::{BoxFuture, ContentBlock, Tool};
use maho_ai::utils::abort::AbortSignal;
use maho_ext_ferryx_agent_state::CloudStatePublisher;
use maho_rpc_proto::machine_op::wire::{MachineOpRequest, OpError, OpOutcome, OpScope, OpState};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::oneshot;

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

/// Transport from the WASM/cloud brain to the connected `mhc-hand` host executor.
pub trait MachineOpTransport: Send + Sync {
    fn execute(&self, request: MachineOpRequest) -> BoxFuture<'static, OpOutcome>;
}

/// RAII guard that removes an abandoned `rpc_id` from `relay_pending` and forwards
/// `machine_op_cancel` onto the JSONL wire whenever a tool invocation is aborted or dropped.
struct RelayPendingGuard {
    pending: PendingReplies,
    emit: OutboundEmitter,
    rpc_id: String,
    op_id: String,
    sender: String,
    completed: bool,
}

impl RelayPendingGuard {
    fn complete(&mut self) {
        self.completed = true;
    }
}

impl Drop for RelayPendingGuard {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        let was_pending = self
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.rpc_id)
            .is_some();
        if was_pending {
            (self.emit)(json!({
                "id": format!("cancel:{}", self.rpc_id),
                "type": "machine_op_cancel",
                "op_id": self.op_id,
                "sender": self.sender,
            }));
        }
    }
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
        let op_id = request.op_id.clone();
        let sender = request.sender.clone();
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

        let mut guard = RelayPendingGuard {
            pending: self.pending.clone(),
            emit: self.emit.clone(),
            rpc_id: rpc_id.clone(),
            op_id,
            sender,
            completed: false,
        };

        Box::pin(async move {
            match rx.await {
                Ok(resp) => {
                    guard.complete();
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
                    guard.complete();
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
    let parsed: SubmitWorkParams = serde_json::from_value(params).map_err(|err| err.to_string())?;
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
    let parsed: WorkStatusParams = serde_json::from_value(params).map_err(|err| err.to_string())?;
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
                "supervisor_work_reply_unknown".to_owned(),
                format!("unknown supervisor.work_request '{request_id}'"),
            )
        })?;
    let _ = sender.send(data);
    Ok(json!({ "delivered": true }))
}

/// Computes the set of excluded tool names for a given session context map,
/// honoring `memory_write = "deny"`, `effect_tools = "deny"`, and `tools_exclude`.
pub fn compute_excluded_tools(context: &BTreeMap<String, String>) -> HashSet<String> {
    let mut excluded = HashSet::new();
    let deny_effects = context.get("memory_write").map(String::as_str) == Some("deny")
        || context.get("effect_tools").map(String::as_str) == Some("deny");
    if deny_effects {
        for name in EFFECT_TOOL_NAMES {
            excluded.insert(name.to_owned());
        }
    }
    if let Some(csv) = context.get("tools_exclude")
        && let Ok(names) = maho_rpc_proto::rpc_input_validation::parse_tools_exclude(csv)
    {
        excluded.extend(names);
    }
    excluded
}

#[derive(Clone)]
pub struct SessionToolContext {
    pub handle: String,
    pub durable_id: String,
    pub cwd: String,
    pub context: BTreeMap<String, String>,
    pub extension_events_enabled: bool,
    pub emit: OutboundEmitter,
    pub work_pending: PendingReplies,
    pub ui_pending: PendingReplies,
    pub publisher: CloudStatePublisher,
    pub hand_transport: Arc<dyn MachineOpTransport>,
}

fn ok_result(text: impl Into<String>) -> AgentToolResult {
    AgentToolResult::text(text)
}

/// What a remote op that did not apply tells the model. A lookup the device's filesystem left unanswered reads
/// like the local stall (its message alone, senpi#6736) instead of a plain `io_error`.
fn failure_text(op_name: &str, error: Option<OpError>) -> String {
    match error {
        Some(err) if err.unanswered_path.is_some() => err.message,
        Some(err) => format!("{}: {}", err.code, err.message),
        None => format!("{op_name} did not apply"),
    }
}

fn err_result(text: impl Into<String>) -> AgentToolResult {
    AgentToolResult {
        content: vec![ContentBlock::text(text)],
        details: Value::Object(Default::default()),
        structured_content: None,
        usage: None,
        nested_calls: None,
        added_tool_names: None,
        terminate: None,
        is_error: Some(true),
    }
}

fn make_agent_tool(
    name: &str,
    label: &str,
    description: &str,
    parameters: Value,
    execute: AgentToolExecute,
) -> AgentTool {
    AgentTool {
        label: label.to_owned(),
        prepare_arguments: None,
        execute,
        replay: None,
        execution_mode: Some(ToolExecutionMode::Sequential),
        tool: Tool {
            name: name.to_owned(),
            description: description.to_owned(),
            parameters,
            output_schema: None,
            freeform: None,
            constrained_sampling: None,
        },
    }
}

pub fn build_session_tools(ctx: &SessionToolContext) -> Vec<AgentTool> {
    let excluded = compute_excluded_tools(&ctx.context);
    let mut tools = Vec::new();
    let seq = Arc::new(AtomicU64::new(0));

    if ctx.context.get("supervisor_tools").map(String::as_str) == Some("work") {
        if !excluded.contains(SUPERVISOR_SUBMIT_WORK_TOOL) {
            tools.push(make_work_tool(
                ctx,
                SUPERVISOR_SUBMIT_WORK_TOOL,
                "Submit Work Goal",
                "Submit an implementation or verification work goal to the Ferryx supervisor.",
                json!({
                    "type": "object",
                    "properties": {
                        "title": { "type": "string", "description": "Short work goal title" },
                        "requirements": {
                            "type": "array",
                            "items": { "type": "string" },
                            "minItems": 1
                        },
                        "worker": {
                            "type": "string",
                            "enum": ["mhc", "pty", "any"]
                        }
                    },
                    "required": ["title", "requirements"],
                    "additionalProperties": false
                }),
                "submit",
                validate_submit_payload,
                seq.clone(),
            ));
        }
        if !excluded.contains(SUPERVISOR_WORK_STATUS_TOOL) {
            tools.push(make_work_tool(
                ctx,
                SUPERVISOR_WORK_STATUS_TOOL,
                "Query Work Goal Status",
                "Query the status of active or specific supervisor work goals.",
                json!({
                    "type": "object",
                    "properties": {
                        "goal_id": { "type": "string" }
                    },
                    "additionalProperties": false
                }),
                "status",
                validate_status_payload,
                seq.clone(),
            ));
        }
    }

    let remote_specs = [
        (
            "read",
            "Read File",
            "fs.read",
            "Read lines from a file inside the confined workspace.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "offset": { "type": "integer", "minimum": 1 },
                    "limit": { "type": "integer", "minimum": 1 }
                },
                "required": ["path"]
            }),
        ),
        (
            "write",
            "Write File",
            "fs.write",
            "Create or overwrite a UTF-8 file inside the confined workspace.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "content": { "type": "string" }
                },
                "required": ["path", "content"]
            }),
        ),
        (
            "edit",
            "Edit File",
            "fs.edit",
            "Replace an exact string in a file inside the confined workspace.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "oldText": { "type": "string" },
                    "newText": { "type": "string" },
                    "replaceAll": { "type": "boolean" }
                },
                "required": ["path", "oldText", "newText"]
            }),
        ),
        (
            "bash",
            "Execute Shell Command",
            "bash.exec",
            "Execute a shell command on the connected host executor (mhc-hand).",
            json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string" },
                    "cwd": { "type": "string" }
                },
                "required": ["command"]
            }),
        ),
    ];

    for (tool_name, label, op_name, desc, schema) in remote_specs {
        if !excluded.contains(tool_name) {
            tools.push(make_remote_hand_tool(
                ctx,
                tool_name,
                label,
                op_name,
                desc,
                schema,
                seq.clone(),
            ));
        }
    }

    if !excluded.contains("ask_user_question") {
        tools.push(make_ask_user_tool(ctx, seq));
    }

    tools
}

async fn wait_abort(signal: Option<&AbortSignal>) {
    match signal {
        Some(sig) => sig.cancelled().await,
        None => std::future::pending::<()>().await,
    }
}

#[allow(clippy::too_many_arguments)]
fn make_work_tool(
    ctx: &SessionToolContext,
    name: &'static str,
    label: &'static str,
    description: &'static str,
    parameters: Value,
    action: &'static str,
    validator: fn(Value) -> Result<Value, String>,
    seq: Arc<AtomicU64>,
) -> AgentTool {
    let ctx = ctx.clone();
    let exec: AgentToolExecute = Arc::new(move |_call_id, params, signal, _on_update| {
        let ctx = ctx.clone();
        let seq = seq.clone();
        Box::pin(async move {
            if signal.as_ref().is_some_and(AbortSignal::aborted) {
                return err_result("aborted");
            }
            if !ctx.extension_events_enabled {
                return err_result(
                    "supervisor_work_unavailable: host did not enable extension_events",
                );
            }
            let payload = match validator(params) {
                Ok(val) => val,
                Err(problem) => {
                    return err_result(format!("supervisor_work_invalid: {problem}"));
                }
            };
            let n = seq.fetch_add(1, Ordering::SeqCst) + 1;
            let request_id = format!("{}:{action}:{n}", ctx.durable_id);
            let (tx, rx) = oneshot::channel();
            ctx.work_pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(request_id.clone(), tx);

            // Invariant 4: top-level `sessionId` is routing handle; `data.sessionId` is durableSessionId.
            (ctx.emit)(json!({
                "type": "extension_event",
                "sessionId": ctx.handle,
                "name": SUPERVISOR_WORK_REQUEST_EVENT,
                "data": {
                    "requestId": request_id,
                    "sessionId": ctx.durable_id,
                    "action": action,
                    "payload": payload,
                }
            }));

            let reply = tokio::select! {
                biased;
                () = wait_abort(signal.as_ref()) => {
                    ctx.work_pending
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(&request_id);
                    return err_result("aborted");
                }
                res = rx => res,
            };

            let Ok(reply) = reply else {
                return err_result("supervisor_work_closed: work reply channel closed");
            };
            if reply.get("ok") == Some(&Value::Bool(true)) {
                let rendered = reply
                    .get("result")
                    .cloned()
                    .unwrap_or_else(|| json!({ "ok": true }));
                ok_result(rendered.to_string())
            } else {
                let code = reply
                    .get("error")
                    .and_then(|e| e.get("code"))
                    .and_then(Value::as_str)
                    .unwrap_or("supervisor_work_rejected");
                let msg = reply
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("work request rejected");
                err_result(format!("{code}: {msg}"))
            }
        })
    });

    make_agent_tool(name, label, description, parameters, exec)
}

#[allow(clippy::too_many_arguments)]
fn make_remote_hand_tool(
    ctx: &SessionToolContext,
    tool_name: &'static str,
    label: &'static str,
    op_name: &'static str,
    description: &'static str,
    parameters: Value,
    seq: Arc<AtomicU64>,
) -> AgentTool {
    let ctx = ctx.clone();
    let exec: AgentToolExecute = Arc::new(move |call_id, params, signal, _on_update| {
        let ctx = ctx.clone();
        let seq = seq.clone();
        Box::pin(async move {
            if signal.as_ref().is_some_and(AbortSignal::aborted) {
                return err_result("aborted");
            }
            let Some(args) = params.as_object().cloned() else {
                return err_result(format!("{tool_name}: arguments must be a JSON object"));
            };
            let n = seq.fetch_add(1, Ordering::SeqCst) + 1;
            let op_id = format!("{}:{call_id}:{n}", ctx.durable_id);
            let request = MachineOpRequest {
                op: op_name.to_owned(),
                args,
                op_id,
                scope: OpScope {
                    root: ctx.cwd.clone(),
                    confined: true,
                },
                sender: ctx.durable_id.clone(),
                cross_owner: false,
                deadline_ms: None,
                env_overlay: BTreeMap::new(),
            };

            // Dropping `exec_fut` when `wait_abort` wins triggers `RelayPendingGuard::drop`,
            // removing the pending entry and emitting `machine_op_cancel` to `mhc-hand`.
            let exec_fut = ctx.hand_transport.execute(request);
            let outcome = tokio::select! {
                biased;
                () = wait_abort(signal.as_ref()) => {
                    return err_result("aborted");
                }
                res = exec_fut => res,
            };

            match outcome.state {
                OpState::Applied => {
                    let resp = outcome.response.unwrap_or_default();
                    if op_name == "fs.read" {
                        let content = resp
                            .get("content")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        ok_result(content)
                    } else if op_name == "bash.exec" {
                        let stdout = resp.get("stdout").and_then(Value::as_str).unwrap_or("");
                        let stderr = resp.get("stderr").and_then(Value::as_str).unwrap_or("");
                        let exit_code = resp.get("exitCode").and_then(Value::as_i64).unwrap_or(0);
                        if exit_code == 0 && stderr.is_empty() {
                            ok_result(stdout.to_owned())
                        } else {
                            ok_result(format!(
                                "exitCode: {exit_code}\nstdout:\n{stdout}\nstderr:\n{stderr}"
                            ))
                        }
                    } else {
                        ok_result(Value::Object(resp).to_string())
                    }
                }
                _ => err_result(failure_text(op_name, outcome.error)),
            }
        })
    });

    make_agent_tool(tool_name, label, description, parameters, exec)
}

fn make_ask_user_tool(ctx: &SessionToolContext, seq: Arc<AtomicU64>) -> AgentTool {
    let ctx = ctx.clone();
    let exec: AgentToolExecute = Arc::new(move |_call_id, params, signal, _on_update| {
        let ctx = ctx.clone();
        let seq = seq.clone();
        Box::pin(async move {
            if signal.as_ref().is_some_and(AbortSignal::aborted) {
                return err_result("aborted");
            }
            let question = params
                .get("question")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|q| !q.is_empty())
                .unwrap_or("Clarification requested by agent")
                .to_owned();

            let n = seq.fetch_add(1, Ordering::SeqCst) + 1;
            let req_id = format!("ui-q-{}-{n}", ctx.handle);
            let (tx, rx) = oneshot::channel();
            ctx.ui_pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(req_id.clone(), tx);

            ctx.publisher.question_asked(&req_id, &question);
            (ctx.emit)(json!({
                "type": "extension_ui_request",
                "id": req_id,
                "sessionId": ctx.handle,
                "method": "question",
                "title": question,
                "question": question,
            }));

            let response = tokio::select! {
                biased;
                () = wait_abort(signal.as_ref()) => {
                    ctx.ui_pending
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(&req_id);
                    ctx.publisher.question_resolved(&req_id);
                    return err_result("aborted");
                }
                res = rx => res,
            };

            ctx.publisher.question_resolved(&req_id);
            let Ok(resp) = response else {
                return err_result("question channel closed");
            };
            if resp.get("cancelled") == Some(&Value::Bool(true)) {
                return err_result("question cancelled by host");
            }
            let answer = resp
                .get("value")
                .or_else(|| resp.get("answer"))
                .and_then(Value::as_str)
                .unwrap_or("acknowledged");
            ok_result(answer.to_owned())
        })
    });

    make_agent_tool(
        "ask_user_question",
        "Ask User Question",
        "Pause the turn in blocked state and request clarification or approval from the owner.",
        json!({
            "type": "object",
            "properties": {
                "question": { "type": "string" }
            },
            "required": ["question"]
        }),
        exec,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_remote_unanswered_lookup_reads_as_a_stall_not_an_io_error() {
        let message = "/mnt/stalled/a.txt: the filesystem did not answer within 5 s, so the call was abandoned";
        let stalled = OpError {
            code: "io_error".to_owned(),
            message: message.to_owned(),
            unanswered_path: Some("/mnt/stalled/a.txt".to_owned()),
        };
        assert_eq!(failure_text("fs.read", Some(stalled)), message);

        let plain = OpError {
            code: "io_error".to_owned(),
            message: "EIO".to_owned(),
            unanswered_path: None,
        };
        assert_eq!(failure_text("fs.read", Some(plain)), "io_error: EIO");
        assert_eq!(failure_text("fs.read", None), "fs.read did not apply");
    }
}
