//! `supervisor_work_tools`: typed supervisor work requests from a conversation session to its hub.
//!
//! The tools register only for a session opened with `context.supervisor_tools = "work"`. Each call
//! validates strictly typed arguments, emits one `supervisor.work_request` extension RPC event and
//! waits for the hub's `supervisor.work_reply` extension request carrying the same request id; the
//! wait ends on that reply or on the call's abort signal, never on a timer.
//!
//! The hub owns authority: actor, channel binding, source message and action grant are derived
//! there, never taken from model arguments; a submit's `project` and `cwd` are only hints the hub
//! resolves against its own projects. No argument is free-form JSON: every tool takes a closed,
//! typed object mirrored from the hub's payload structs, and unknown fields are refused.
//!
//! URLs, commands and paths appear only in the typed fields the hub defines for them, and nothing
//! here fetches or runs them. A submit's done `checks` ([`checks`]: argv without a shell, a
//! worktree-relative file hash or JSON field, an http(s) status/body, a merged pull request) are
//! admitted and run by the hub itself; a secretary watch (`supervisor_watch`: a pull request, an
//! http(s) URL, an absolute file, an argv without a shell, a mail sender or the calendar) is polled
//! by the hub's own timer. A calendar event is only proposed (`calendar_propose_event`);
//! `calendar_decide` relays the owner's decision, which the hub honours only when the owner's own
//! later message names the proposal.
//!
//! `supervisor_correct_work` only relays a follow-up to a goal the hub already admitted; the hub
//! decides whether that goal is still running and in this conversation's scope. The fleet session
//! tools ([`sessions`]) name a session only by the `sessionRef` the hub's own `list_sessions`
//! reported: the hub resolves it against its fleet, refuses sending, answering and stopping from
//! its hub-event conversation, and passes every prompt answer through its own decision gate, so a
//! model can neither reach a session the hub does not see nor answer a prompt the hub would not.
//! Owner actions (approve work, pause, resume, cancel work, teach, forget) are not model-callable.
mod checks;
mod secretary;
mod sessions;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use maho_ext_api::{
    ExtensionApi, ExtensionFailure, ExtensionSessionProfile, ToolDefinition, ToolError,
    ToolExecutionMode, ToolResult,
};
use maho_rpc::rpc_input_validation::{SUPERVISOR_TOOLS_CONTEXT_KEY, SUPERVISOR_TOOLS_WORK};
use serde::Deserialize;
use serde_json::{Value, json};

pub const SUPERVISOR_WORK_TOOLS_PATH: &str = "<builtin:supervisor-work-tools>";
pub const SUPERVISOR_SUBMIT_WORK_TOOL: &str = "supervisor_submit_work";
pub const SUPERVISOR_WORK_STATUS_TOOL: &str = "supervisor_work_status";
pub const SUPERVISOR_RECOMMEND_OPTION_TOOL: &str = "supervisor_recommend_option";
pub use secretary::SECRETARY_TOOL_NAMES;
pub use sessions::{SESSION_TOOL_NAMES, SUPERVISOR_CORRECT_WORK_TOOL};
/// The tools a supervisor work session cannot open without; the others register beside them and a
/// client may exclude them (`tools_exclude`) without losing the role.
pub const SUPERVISOR_WORK_TOOL_NAMES: [&str; 2] =
    [SUPERVISOR_SUBMIT_WORK_TOOL, SUPERVISOR_WORK_STATUS_TOOL];
/// Extension RPC event carrying one typed request to the hub.
pub const SUPERVISOR_WORK_REQUEST_EVENT: &str = "supervisor.work_request";
/// Extension request name the hub answers a work request with.
pub const SUPERVISOR_WORK_REPLY_REQUEST: &str = "supervisor.work_reply";
const MAX_TITLE_CHARS: usize = 200;
const MAX_REQUIREMENTS: usize = 20;
const MAX_REQUIREMENT_CHARS: usize = 4_000;
const MAX_GOAL_ID_CHARS: usize = 128;
const MAX_PROJECT_CHARS: usize = 200;
const MAX_CWD_CHARS: usize = 4_096;
const MAX_QUESTION_ID_CHARS: usize = 128;
const MAX_OPTION_INDEX: usize = 100;
const MAX_REASON_CHARS: usize = 200;

type Pending = Arc<Mutex<BTreeMap<String, tokio::sync::oneshot::Sender<Value>>>>;

/// The session asked for the supervisor work tools.
pub fn supervisor_work_tools_requested(profile: &ExtensionSessionProfile) -> bool {
    profile
        .session_context
        .get(SUPERVISOR_TOOLS_CONTEXT_KEY)
        .map(String::as_str)
        == Some(SUPERVISOR_TOOLS_WORK)
}

#[derive(Clone, Copy, Debug, Deserialize, serde::Serialize, PartialEq, Eq)]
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
    #[serde(default)]
    project: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    checks: Vec<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecommendOptionParams {
    question_id: String,
    option_index: usize,
    reason: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkStatusParams {
    #[serde(default)]
    goal_id: Option<String>,
}

fn bounded(field: &str, value: &str, max: usize) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(format!("{field} must not be empty"));
    }
    if trimmed.chars().count() > max {
        return Err(format!("{field} exceeds {max} characters"));
    }
    Ok(trimmed.to_owned())
}

/// A bounded id of ASCII letters, digits, `-`, `_`, `.` and `:`.
fn identifier(field: &str, value: &str, max: usize) -> Result<String, String> {
    let value = bounded(field, value, max)?;
    if value.starts_with('.')
        || !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
    {
        return Err(format!("{field} must be an identifier"));
    }
    Ok(value)
}

/// A goal id as the hub's receipts print it: ASCII letters, digits, `-` and `_`.
fn goal_id(value: &str) -> Result<String, String> {
    let goal = bounded("goal_id", value, MAX_GOAL_ID_CHARS)?;
    if goal
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        Ok(goal)
    } else {
        Err("goal_id must be an identifier".to_owned())
    }
}

fn submit_payload(params: Value) -> Result<Value, String> {
    let params: SubmitWorkParams =
        serde_json::from_value(params).map_err(|error| error.to_string())?;
    if params.requirements.is_empty() || params.requirements.len() > MAX_REQUIREMENTS {
        return Err(format!(
            "requirements must list 1 to {MAX_REQUIREMENTS} items"
        ));
    }
    let requirements = params
        .requirements
        .iter()
        .map(|item| bounded("requirement", item, MAX_REQUIREMENT_CHARS))
        .collect::<Result<Vec<_>, _>>()?;
    let mut payload = serde_json::Map::new();
    payload.insert(
        "title".into(),
        json!(bounded("title", &params.title, MAX_TITLE_CHARS)?),
    );
    payload.insert(
        "worker".into(),
        json!(params.worker.unwrap_or(WorkerKind::Any)),
    );
    if let Some(project) = params.project.filter(|project| !project.trim().is_empty()) {
        payload.insert(
            "project".into(),
            json!(bounded("project", &project, MAX_PROJECT_CHARS)?),
        );
    }
    if let Some(cwd) = params.cwd.filter(|cwd| !cwd.trim().is_empty()) {
        let cwd = bounded("cwd", &cwd, MAX_CWD_CHARS)?;
        if !std::path::Path::new(&cwd).is_absolute() {
            return Err("cwd must be an absolute path".into());
        }
        payload.insert("cwd".into(), json!(cwd));
    }
    let checks = checks::checks_payload(params.checks, requirements.len())?;
    if !checks.is_empty() {
        payload.insert("checks".into(), json!(checks));
    }
    payload.insert("requirements".into(), json!(requirements));
    Ok(Value::Object(payload))
}

fn recommend_option_payload(params: Value) -> Result<Value, String> {
    let params: RecommendOptionParams =
        serde_json::from_value(params).map_err(|error| error.to_string())?;
    if !(1..=MAX_OPTION_INDEX).contains(&params.option_index) {
        return Err(format!("option_index must be 1 to {MAX_OPTION_INDEX}"));
    }
    let reason = bounded("reason", &params.reason, MAX_REASON_CHARS)?;
    if reason.contains(['\n', '\r']) {
        return Err("reason must be one line".into());
    }
    Ok(json!({
        "questionId":identifier("question_id", &params.question_id, MAX_QUESTION_ID_CHARS)?,
        "optionIndex":params.option_index,
        "reason":reason,
    }))
}

fn status_payload(params: Value) -> Result<Value, String> {
    let params: WorkStatusParams =
        serde_json::from_value(params).map_err(|error| error.to_string())?;
    let goal = params.goal_id.as_deref().map(goal_id).transpose()?;
    Ok(json!({"goalId":goal}))
}

/// Hands a hub reply to the waiting call; an unknown or malformed reply is a typed failure.
fn deliver_reply(pending: &Pending, data: Value) -> Result<Value, ExtensionFailure> {
    let failure = |message: String| {
        ExtensionFailure::classified(
            message,
            None,
            Some("supervisor_work_reply_invalid".to_owned()),
        )
    };
    let request_id = data
        .get("requestId")
        .and_then(Value::as_str)
        .ok_or_else(|| failure("supervisor.work_reply requires a string requestId".into()))?;
    if !data.get("ok").is_some_and(Value::is_boolean) {
        return Err(failure(
            "supervisor.work_reply requires a boolean ok".into(),
        ));
    }
    let sender = pending
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(request_id)
        .ok_or_else(|| failure(format!("no pending supervisor work request {request_id}")))?;
    sender
        .send(data)
        .map_err(|_| failure("the supervisor work call already ended".into()))?;
    Ok(json!({"delivered":true}))
}

fn reply_result(reply: Value) -> Result<ToolResult, ToolError> {
    if reply["ok"] == true {
        let result = reply.get("result").cloned().unwrap_or(Value::Null);
        return Ok(ToolResult {
            content: vec![maho_ext_api::ToolContent::text(result.to_string())],
            details: Some(result),
            structured_content: None,
            is_error: None,
        });
    }
    let code = reply["error"]["code"].as_str().unwrap_or("rejected");
    let message = reply["error"]["message"]
        .as_str()
        .unwrap_or("the hub rejected the request");
    Err(ToolError::Message(format!(
        "supervisor_work_rejected: {code}: {message}"
    )))
}

struct WorkTool {
    name: &'static str,
    action: &'static str,
    description: &'static str,
    parameters: Value,
    payload: fn(Value) -> Result<Value, String>,
}

fn work_tool(
    tool: WorkTool,
    emitter: Arc<ExtensionApi>,
    pending: Pending,
    counter: Arc<AtomicU64>,
) -> ToolDefinition {
    let WorkTool {
        name,
        action,
        description,
        parameters,
        payload,
    } = tool;
    let mut definition = ToolDefinition::new(
        name,
        description,
        parameters,
        Arc::new(move |call| {
            let (emitter, pending, counter) = (emitter.clone(), pending.clone(), counter.clone());
            Box::pin(async move {
                let payload = payload(call.params).map_err(|error| {
                    ToolError::Message(format!("supervisor_work_invalid: {error}"))
                })?;
                call.signal.check()?;
                let session = call
                    .context
                    .map(|context| context.session_manager().session_id().to_owned())
                    .unwrap_or_default();
                let request_id = format!(
                    "{session}:{action}:{}",
                    counter.fetch_add(1, Ordering::SeqCst) + 1
                );
                let (sender, receiver) = tokio::sync::oneshot::channel();
                pending
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(request_id.clone(), sender);
                let request = json!({"requestId":request_id,"sessionId":session,"action":action,"payload":payload});
                if let Err(error) = emitter.rpc_emit(SUPERVISOR_WORK_REQUEST_EVENT, &request) {
                    pending
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(&request_id);
                    return Err(ToolError::Message(format!(
                        "supervisor_work_unavailable: {}",
                        error.message
                    )));
                }
                let reply = tokio::select! {
                    reply = receiver => reply.map_err(|_| ToolError::Message("supervisor_work_unavailable: the hub reply channel closed".into()))?,
                    () = call.signal.cancelled() => {
                        pending.lock().unwrap_or_else(PoisonError::into_inner).remove(&request_id);
                        return Err(ToolError::Aborted);
                    }
                };
                reply_result(reply)
            })
        }),
    );
    definition.execution_mode = Some(ToolExecutionMode::Sequential);
    definition
}

/// Registers the typed supervisor work tools and the hub reply handler for a requesting session;
/// every other session gets nothing.
pub fn register_supervisor_work_tools(api: &mut ExtensionApi) -> Result<(), ExtensionFailure> {
    if !supervisor_work_tools_requested(&api.profile) {
        return Ok(());
    }
    let pending: Pending = Arc::default();
    let replies = pending.clone();
    api.rpc_handle(
        SUPERVISOR_WORK_REPLY_REQUEST,
        Arc::new(move |data| {
            let result = deliver_reply(&replies, data);
            Box::pin(async move { result })
        }),
    )?;
    let emitter = Arc::new(ExtensionApi::new(
        api.registered.clone(),
        api.profile.clone(),
        api.events.clone(),
        api.runtime.clone(),
    ));
    let counter = Arc::new(AtomicU64::new(0));
    for tool in work_tools() {
        api.try_register_tool(work_tool(
            tool,
            emitter.clone(),
            pending.clone(),
            counter.clone(),
        ))?;
    }
    Ok(())
}

/// Every work tool, in registration order: submit, status, recommend, correct, the secretary
/// tools, then the fleet session tools.
fn work_tools() -> Vec<WorkTool> {
    let submit = WorkTool {
        name: SUPERVISOR_SUBMIT_WORK_TOOL,
        action: "submit",
        description: "Submit an execution request to the supervisor hub. The hub derives the requester, source message and action grant, resolves the project, authorizes the work and dispatches it; this tool only describes the work. Give every requirement one check the hub can run itself (`checks`, or inline as `<text> | check: <spec>`); a requirement without one is refused. Returns the hub's persisted admission receipt, or a question for the owner when the project or host is ambiguous (then call supervisor_recommend_option).",
        parameters: json!({"type":"object","additionalProperties":false,"required":["title","requirements"],"properties":{
            "title":{"type":"string","maxLength":MAX_TITLE_CHARS,"description":"Short title of the requested work."},
            "requirements":{"type":"array","minItems":1,"maxItems":MAX_REQUIREMENTS,"items":{"type":"string","maxLength":MAX_REQUIREMENT_CHARS},"description":"Verifiable requirements the work must satisfy."},
            "worker":{"type":"string","enum":["mhc","pty","any"],"description":"Preferred worker kind; the hub decides."},
            "project":{"type":"string","maxLength":MAX_PROJECT_CHARS,"description":"Project name or repository basename the work belongs to, when the owner named one. A hint: one that names no single project is ignored and the owner is asked."},
            "cwd":{"type":"string","maxLength":MAX_CWD_CHARS,"description":"Absolute working directory the work is about. A hint that only counts inside a project checkout."},
            "checks":{"type":"array","maxItems":MAX_REQUIREMENTS,"items":checks::check_schema(),"description":"Done checks the hub runs itself, one per requirement (in order, or by `requirement` number). Prefer command, pr_merged, file_hash, json_field or http; owner_confirms only when nothing can run."}}}),
        payload: submit_payload,
    };
    let status = WorkTool {
        name: SUPERVISOR_WORK_STATUS_TOOL,
        action: "status",
        description: "Read the supervisor hub's current state of admitted work in this conversation's scope, or of one goal.",
        parameters: json!({"type":"object","additionalProperties":false,"properties":{
            "goal_id":{"type":"string","maxLength":MAX_GOAL_ID_CHARS,"description":"Goal id from an earlier receipt; omit for the whole scope."}}}),
        payload: status_payload,
    };
    let recommend = WorkTool {
        name: SUPERVISOR_RECOMMEND_OPTION_TOOL,
        action: "recommend_option",
        description: "Recommend one option of an owner question the hub asked for this conversation (a submit that needed a project or host choice). option_index is the 1-based option as the owner reads the list; reason is one line saying why. The owner still chooses; without this call the question recommends nothing.",
        parameters: json!({"type":"object","additionalProperties":false,"required":["question_id","option_index","reason"],"properties":{
            "question_id":{"type":"string","maxLength":MAX_QUESTION_ID_CHARS,"description":"questionId from the hub's question."},
            "option_index":{"type":"integer","minimum":1,"maximum":MAX_OPTION_INDEX,"description":"1-based option number."},
            "reason":{"type":"string","maxLength":MAX_REASON_CHARS,"description":"One line, why this option."}}}),
        payload: recommend_option_payload,
    };
    [submit, status, recommend, sessions::correct_tool()]
        .into_iter()
        .chain(secretary::secretary_tools())
        .chain(sessions::session_tools())
        .collect()
}

/// The always-assembled builtin factory; it registers nothing unless the session asks for it.
pub fn supervisor_work_tools_factory() -> maho_ext_host::loader::NativeAsyncExtensionFactory {
    maho_ext_host::loader::NativeAsyncExtensionFactory {
        path: SUPERVISOR_WORK_TOOLS_PATH.to_owned(),
        source_info: super::default_extensions::builtin_source_info(SUPERVISOR_WORK_TOOLS_PATH),
        factory: Arc::new(|api| {
            let result = register_supervisor_work_tools(api);
            Box::pin(async move { result })
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn api(context: &[(&str, &str)]) -> ExtensionApi {
        let profile = ExtensionSessionProfile {
            session_context: context
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
            ..Default::default()
        };
        ExtensionApi::new(
            maho_ext_api::LoadedExtension::new(
                SUPERVISOR_WORK_TOOLS_PATH,
                Default::default(),
                Default::default(),
            ),
            profile,
            Default::default(),
            Default::default(),
        )
    }

    #[test]
    fn only_the_work_role_registers_tools() {
        let mut plain = api(&[]);
        register_supervisor_work_tools(&mut plain).unwrap();
        assert!(plain.registered.tools.is_empty() && plain.registered.rpc_handlers.is_empty());
        let mut work = api(&[("supervisor_tools", "work")]);
        register_supervisor_work_tools(&mut work).unwrap();
        let names = work
            .registered
            .tools
            .iter()
            .map(|tool| tool.definition.name.as_str())
            .collect::<Vec<_>>();
        let expected = SUPERVISOR_WORK_TOOL_NAMES
            .into_iter()
            .chain([
                SUPERVISOR_RECOMMEND_OPTION_TOOL,
                SUPERVISOR_CORRECT_WORK_TOOL,
            ])
            .chain(SECRETARY_TOOL_NAMES)
            .chain(SESSION_TOOL_NAMES)
            .collect::<Vec<_>>();
        assert_eq!(names, expected);
        assert!(
            work.registered
                .rpc_handlers
                .contains_key(SUPERVISOR_WORK_REPLY_REQUEST)
        );
    }

    #[test]
    fn arguments_are_typed_and_closed() {
        assert!(submit_payload(json!({"title":"t","requirements":["r"],"worker":"pty"})).is_ok());
        for invalid in [
            json!({"title":"t","requirements":[]}),
            json!({"title":" ","requirements":["r"]}),
            json!({"title":"t","requirements":["r"],"url":"http://x"}),
            json!({"title":"t","requirements":["r"],"command":"rm -rf /"}),
            json!({"title":"t","requirements":["r"],"worker":"shell"}),
            json!({"title":"t","requirements":[""]}),
        ] {
            assert!(submit_payload(invalid.clone()).is_err(), "{invalid}");
        }
        assert_eq!(status_payload(json!({})).unwrap(), json!({"goalId":null}));
        assert!(status_payload(json!({"goal_id":"g-1"})).is_ok());
        assert!(status_payload(json!({"goal_id":"../etc"})).is_err());
        assert!(status_payload(json!({"goal_id":"g-1","action":"approve"})).is_err());
    }

    /// Every tool sends the action name the hub's parser serves (`parse_work_call`, including the
    /// `correct` and fleet session actions, and the secretary `ACTIONS` table).
    #[test]
    fn tools_send_the_hub_action_names() {
        let actions = work_tools()
            .iter()
            .map(|tool| tool.action)
            .collect::<Vec<_>>();
        assert_eq!(
            actions,
            [
                "submit",
                "status",
                "recommend_option",
                "correct",
                "remind",
                "watch",
                "schedule",
                "list_jobs",
                "cancel_job",
                "calendar_list",
                "calendar_propose_event",
                "calendar_decide",
                "list_sessions",
                "read_session",
                "answer_prompt",
                "send_to_session",
                "stop_session"
            ]
        );
    }

    #[test]
    fn submit_scope_hints_and_checks_map_to_the_hub_payload() {
        let root = if cfg!(windows) { "C:\\repo" } else { "/repo" };
        let sha = "A".repeat(64);
        let payload = submit_payload(json!({
            "title":"ship",
            "requirements":["tests pass","pr merged","version bumped","report written","site up","looks right"],
            "worker":"mhc",
            "project":" ferryx ",
            "cwd":root,
            "checks":[
                {"kind":"command","argv":["cargo","test"],"cwd":"crates/hub","timeout":120,"stdout_pattern":"test result: ok"},
                {"kind":"pr_merged","repo":"acme/app","number":3},
                {"kind":"json_field","path":"package.json","pointer":"/version","equals":"1.2.0"},
                {"kind":"file_hash","path":"out/report.json","sha256":sha},
                {"kind":"http","url":"https://example.com/health","status":200,"body_pattern":"ok"},
                {"kind":"owner_confirms","question":"Does the page look right?"}
            ]
        }))
        .unwrap();
        assert_eq!(
            payload,
            json!({
                "title":"ship",
                "requirements":["tests pass","pr merged","version bumped","report written","site up","looks right"],
                "worker":"mhc",
                "project":"ferryx",
                "cwd":root,
                "checks":[
                    {"kind":"command","argv":["cargo","test"],"cwd":"crates/hub","timeout":120,"stdout_pattern":"test result: ok"},
                    {"kind":"pr_merged","repo":"acme/app","number":3},
                    {"kind":"json_field","path":"package.json","pointer":"/version","equals":"1.2.0"},
                    {"kind":"file_hash","path":"out/report.json","sha256":"a".repeat(64)},
                    {"kind":"http","url":"https://example.com/health","status":200,"body_pattern":"ok"},
                    {"kind":"owner_confirms","question":"Does the page look right?"}
                ]
            })
        );
        assert_eq!(
            submit_payload(json!({"title":"t","requirements":["a","b"],"checks":[
                {"requirement":2,"kind":"pr_merged","repo":"acme/app","branch":"feat/x"},
                {"requirement":1,"kind":"command","argv":["cargo","test"]}
            ]}))
            .unwrap()["checks"],
            json!([
                {"requirement":2,"kind":"pr_merged","repo":"acme/app","branch":"feat/x"},
                {"requirement":1,"kind":"command","argv":["cargo","test"]}
            ])
        );
        let old_shape =
            submit_payload(json!({"title":"t","requirements":["r"],"project":" "})).unwrap();
        assert_eq!(
            old_shape,
            json!({"title":"t","requirements":["r"],"worker":"any"})
        );
        for invalid in [
            json!({"title":"t","requirements":["r"],"cwd":"relative/dir"}),
            json!({"title":"t","requirements":["r"],"checks":[{"kind":"command","argv":["sh","-c","cargo test"]}]}),
            json!({"title":"t","requirements":["r"],"checks":[{"kind":"command","argv":["cargo"],"timeout":121}]}),
            json!({"title":"t","requirements":["r"],"checks":[{"kind":"command","argv":["cargo"],"cwd":"../up"}]}),
            json!({"title":"t","requirements":["r"],"checks":[{"kind":"command","argv":[]}]}),
            json!({"title":"t","requirements":["r"],"checks":[{"kind":"command","argv":["cargo"],"shell":true}]}),
            json!({"title":"t","requirements":["r"],"checks":[{"kind":"pr_merged","repo":"acme","number":1}]}),
            json!({"title":"t","requirements":["r"],"checks":[{"kind":"pr_merged","repo":"acme/app","number":1,"branch":"b"}]}),
            json!({"title":"t","requirements":["r"],"checks":[{"kind":"file_hash","path":"/tmp/out","sha256":"a".repeat(64)}]}),
            json!({"title":"t","requirements":["r"],"checks":[{"kind":"file_hash","path":"out","sha256":"xyz"}]}),
            json!({"title":"t","requirements":["r"],"checks":[{"kind":"json_field","path":"p.json","pointer":"version","equals":"1"}]}),
            json!({"title":"t","requirements":["r"],"checks":[{"kind":"http","url":"ftp://example.com"}]}),
            json!({"title":"t","requirements":["r"],"checks":[{"kind":"http","url":"https://example.com","status":700}]}),
            json!({"title":"t","requirements":["r"],"checks":[{"kind":"owner_confirms","question":" "}]}),
            json!({"title":"t","requirements":["r"],"checks":[{"kind":"closed","repo":"acme/app"}]}),
            json!({"title":"t","requirements":["r"],"checks":["command [\"cargo\"]"]}),
            json!({"title":"t","requirements":["r"],"checks":[{"kind":"command","argv":["a"]},{"kind":"command","argv":["b"]}]}),
            json!({"title":"t","requirements":["a","b"],"checks":[{"requirement":1,"kind":"command","argv":["a"]},{"kind":"command","argv":["b"]}]}),
            json!({"title":"t","requirements":["a","b"],"checks":[{"requirement":1,"kind":"command","argv":["a"]},{"requirement":1,"kind":"command","argv":["b"]}]}),
            json!({"title":"t","requirements":["r"],"checks":[{"requirement":0,"kind":"command","argv":["a"]}]}),
        ] {
            assert!(submit_payload(invalid.clone()).is_err(), "{invalid}");
        }
    }

    #[test]
    fn recommend_option_is_one_typed_line() {
        assert_eq!(
            recommend_option_payload(
                json!({"question_id":"q-7","option_index":2,"reason":" ferryx owns that repo "})
            )
            .unwrap(),
            json!({"questionId":"q-7","optionIndex":2,"reason":"ferryx owns that repo"})
        );
        for invalid in [
            json!({"question_id":"q-7","option_index":0,"reason":"r"}),
            json!({"question_id":"q-7","option_index":2,"reason":"two\nlines"}),
            json!({"question_id":"q-7","option_index":2,"reason":"x".repeat(201)}),
            json!({"question_id":"q 7","option_index":2,"reason":"r"}),
            json!({"question_id":"q-7","option_index":2}),
            json!({"question_id":"q-7","option_index":2,"reason":"r","approve":true}),
        ] {
            assert!(
                recommend_option_payload(invalid.clone()).is_err(),
                "{invalid}"
            );
        }
    }

    #[tokio::test]
    async fn a_call_round_trips_through_the_hub_reply() {
        let mut work = api(&[("supervisor_tools", "work")]);
        let (seen, request) = tokio::sync::oneshot::channel::<Value>();
        let seen = Mutex::new(Some(seen));
        let _subscription = work.events.on(
            "senpi:extension-rpc-event",
            Arc::new(move |event| {
                if event["name"] == SUPERVISOR_WORK_REQUEST_EVENT
                    && let Some(seen) = seen.lock().unwrap_or_else(PoisonError::into_inner).take()
                {
                    let _ = seen.send(event["data"].clone());
                }
            }),
        );
        register_supervisor_work_tools(&mut work).unwrap();
        let submit = work
            .registered
            .tools
            .iter()
            .find(|tool| tool.definition.name == SUPERVISOR_SUBMIT_WORK_TOOL)
            .unwrap()
            .definition
            .execute
            .clone();
        let reply = work.registered.rpc_handlers[SUPERVISOR_WORK_REPLY_REQUEST].clone();
        let call = tokio::spawn(async move {
            submit(maho_ext_api::ToolCall {
                id: "call",
                params: json!({"title":"ship","requirements":["tests pass"]}),
                signal: Default::default(),
                on_update: None,
                context: None,
            })
            .await
        });
        let request = request.await.unwrap();
        assert_eq!(request["action"], "submit");
        assert_eq!(
            request["payload"],
            json!({"title":"ship","requirements":["tests pass"],"worker":"any"})
        );
        assert!(
            reply(json!({"requestId":"unknown","ok":true}))
                .await
                .is_err()
        );
        reply(json!({"requestId":request["requestId"],"ok":true,"result":{"goalId":"g-1","state":"ready"}})).await.unwrap();
        let result = call.await.unwrap().unwrap();
        assert_eq!(
            result.details,
            Some(json!({"goalId":"g-1","state":"ready"}))
        );
    }

    #[tokio::test]
    async fn a_secretary_call_sends_its_hub_action_and_payload() {
        let mut work = api(&[("supervisor_tools", "work")]);
        let (seen, request) = tokio::sync::oneshot::channel::<Value>();
        let seen = Mutex::new(Some(seen));
        let _subscription = work.events.on(
            "senpi:extension-rpc-event",
            Arc::new(move |event| {
                if event["name"] == SUPERVISOR_WORK_REQUEST_EVENT
                    && let Some(seen) = seen.lock().unwrap_or_else(PoisonError::into_inner).take()
                {
                    let _ = seen.send(event["data"].clone());
                }
            }),
        );
        register_supervisor_work_tools(&mut work).unwrap();
        let remind = work
            .registered
            .tools
            .iter()
            .find(|tool| tool.definition.name == secretary::SUPERVISOR_REMIND_TOOL)
            .unwrap()
            .definition
            .execute
            .clone();
        let reply = work.registered.rpc_handlers[SUPERVISOR_WORK_REPLY_REQUEST].clone();
        let call = tokio::spawn(async move {
            remind(maho_ext_api::ToolCall {
                id: "call",
                params: json!({"text":"call mom","in_seconds":600}),
                signal: Default::default(),
                on_update: None,
                context: None,
            })
            .await
        });
        let request = request.await.unwrap();
        assert_eq!(
            request,
            json!({"requestId":request["requestId"],"sessionId":"","action":"remind","payload":{"text":"call mom","inSeconds":600}})
        );
        reply(json!({"requestId":request["requestId"],"ok":false,"error":{"code":"SECRETARY_INVALID","message":"no"}})).await.unwrap();
        let Err(ToolError::Message(message)) = call.await.unwrap() else {
            panic!("a rejected secretary call is a tool error");
        };
        assert!(message.contains("SECRETARY_INVALID"), "{message}");
    }

    #[tokio::test]
    async fn an_aborted_call_stops_waiting_and_forgets_its_request() {
        let mut work = api(&[("supervisor_tools", "work")]);
        let (seen, request) = tokio::sync::oneshot::channel::<Value>();
        let seen = Mutex::new(Some(seen));
        let _subscription = work.events.on(
            "senpi:extension-rpc-event",
            Arc::new(move |event| {
                if let Some(seen) = seen.lock().unwrap_or_else(PoisonError::into_inner).take() {
                    let _ = seen.send(event["data"].clone());
                }
            }),
        );
        register_supervisor_work_tools(&mut work).unwrap();
        let status = work
            .registered
            .tools
            .iter()
            .find(|tool| tool.definition.name == SUPERVISOR_WORK_STATUS_TOOL)
            .unwrap()
            .definition
            .execute
            .clone();
        let reply = work.registered.rpc_handlers[SUPERVISOR_WORK_REPLY_REQUEST].clone();
        let signal = maho_ext_api::AbortSignal::default();
        let call_signal = signal.clone();
        let call = tokio::spawn(async move {
            status(maho_ext_api::ToolCall {
                id: "call",
                params: json!({}),
                signal: call_signal,
                on_update: None,
                context: None,
            })
            .await
        });
        let request = request.await.unwrap();
        signal.abort();
        assert!(matches!(call.await.unwrap(), Err(ToolError::Aborted)));
        assert!(
            reply(json!({"requestId":request["requestId"],"ok":true}))
                .await
                .is_err()
        );
    }
}
