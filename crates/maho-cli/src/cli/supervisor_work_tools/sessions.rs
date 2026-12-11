//! Goal correction and fleet session tools, mirrored field-for-field from the Ferryx hub's
//! `parse_work_call` (`meta/mhc_supervisor.rs`: `CorrectPayload`, `ReadPayload`,
//! `AnswerPayload`, `SendPayload`, `StopPayload`).
//!
//! Model arguments are snake_case; the hub payload is the camelCase shape it parses with unknown
//! fields refused. A session is named only by the `sessionRef` (`<hostId>:<backendSessionId>`)
//! the hub's `list_sessions` reported; the hub resolves it against its own fleet, refuses send,
//! answer and stop in its hub-event conversation, and gates every answer through its own
//! decision. Nothing here reaches a session directly.
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{MAX_GOAL_ID_CHARS, MAX_REQUIREMENT_CHARS, WorkTool, bounded, goal_id};

pub const SUPERVISOR_CORRECT_WORK_TOOL: &str = "supervisor_correct_work";
pub const SUPERVISOR_LIST_SESSIONS_TOOL: &str = "supervisor_list_sessions";
pub const SUPERVISOR_READ_SESSION_TOOL: &str = "supervisor_read_session";
pub const SUPERVISOR_ANSWER_PROMPT_TOOL: &str = "supervisor_answer_prompt";
pub const SUPERVISOR_SEND_TO_SESSION_TOOL: &str = "supervisor_send_to_session";
pub const SUPERVISOR_STOP_SESSION_TOOL: &str = "supervisor_stop_session";
pub const SESSION_TOOL_NAMES: [&str; 5] = [
    SUPERVISOR_LIST_SESSIONS_TOOL,
    SUPERVISOR_READ_SESSION_TOOL,
    SUPERVISOR_ANSWER_PROMPT_TOOL,
    SUPERVISOR_SEND_TO_SESSION_TOOL,
    SUPERVISOR_STOP_SESSION_TOOL,
];

/// The hub's `MAX_READ_LINES`.
const MAX_READ_LINES: usize = 400;
const MAX_SESSION_REF_CHARS: usize = 1_024;
const MAX_PROMPT_ID_CHARS: usize = 256;
const MAX_SCREEN_REVISION_CHARS: usize = 256;
const MAX_OPTION_INDEX: usize = 99;
const MAX_SEND_CHARS: usize = 4_000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CorrectParams {
    goal_id: String,
    text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListParams {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadParams {
    session_ref: String,
    #[serde(default)]
    lines: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AnswerParams {
    session_ref: String,
    prompt_id: String,
    #[serde(default)]
    screen_revision: Option<String>,
    option_index: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendParams {
    session_ref: String,
    text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StopParams {
    session_ref: String,
}

fn parse_params<T: for<'de> Deserialize<'de>>(params: Value) -> Result<T, String> {
    let params = if params.is_null() { json!({}) } else { params };
    serde_json::from_value(params).map_err(|error| error.to_string())
}

/// `<hostId>:<backendSessionId>`, both parts non-empty, no whitespace or control characters
/// (the hub's `SessionRef::parse`, which also splits a paired computer's URL host id).
fn session_ref(value: &str) -> Result<String, String> {
    let session = bounded("session_ref", value, MAX_SESSION_REF_CHARS)?;
    if session.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("session_ref must be a sessionRef from supervisor_list_sessions".into());
    }
    let split = match session.find(':') {
        Some(first) if session[first..].starts_with("://") => session[first + 3..]
            .find("/host/")
            .map(|at| at + first + 3 + "/host/".len())
            .and_then(|marker| session[marker..].find(':').map(|colon| marker + colon)),
        other => other,
    };
    match split {
        Some(at) if at > 0 && at + 1 < session.len() => Ok(session),
        _ => Err(
            "session_ref must be <hostId>:<backendSessionId> from supervisor_list_sessions".into(),
        ),
    }
}

fn correct_payload(params: Value) -> Result<Value, String> {
    let params: CorrectParams = parse_params(params)?;
    Ok(json!({
        "goalId":goal_id(&params.goal_id)?,
        "text":bounded("text", &params.text, MAX_REQUIREMENT_CHARS)?,
    }))
}

fn list_payload(params: Value) -> Result<Value, String> {
    let ListParams {} = parse_params(params)?;
    Ok(json!({}))
}

fn read_payload(params: Value) -> Result<Value, String> {
    let params: ReadParams = parse_params(params)?;
    let mut payload = Map::new();
    payload.insert(
        "sessionRef".into(),
        json!(session_ref(&params.session_ref)?),
    );
    if let Some(lines) = params.lines {
        if !(1..=MAX_READ_LINES).contains(&lines) {
            return Err(format!("lines must be 1 to {MAX_READ_LINES}"));
        }
        payload.insert("lines".into(), json!(lines));
    }
    Ok(Value::Object(payload))
}

fn answer_payload(params: Value) -> Result<Value, String> {
    let params: AnswerParams = parse_params(params)?;
    if params.option_index > MAX_OPTION_INDEX {
        return Err(format!("option_index must be 0 to {MAX_OPTION_INDEX}"));
    }
    let mut payload = Map::new();
    payload.insert(
        "sessionRef".into(),
        json!(session_ref(&params.session_ref)?),
    );
    payload.insert(
        "promptId".into(),
        json!(bounded(
            "prompt_id",
            &params.prompt_id,
            MAX_PROMPT_ID_CHARS
        )?),
    );
    if let Some(revision) = params
        .screen_revision
        .filter(|revision| !revision.trim().is_empty())
    {
        payload.insert(
            "screenRevision".into(),
            json!(bounded(
                "screen_revision",
                &revision,
                MAX_SCREEN_REVISION_CHARS
            )?),
        );
    }
    payload.insert("optionIndex".into(), json!(params.option_index));
    Ok(Value::Object(payload))
}

fn send_payload(params: Value) -> Result<Value, String> {
    let params: SendParams = parse_params(params)?;
    Ok(json!({
        "sessionRef":session_ref(&params.session_ref)?,
        "text":bounded("text", &params.text, MAX_SEND_CHARS)?,
    }))
}

fn stop_payload(params: Value) -> Result<Value, String> {
    let params: StopParams = parse_params(params)?;
    Ok(json!({"sessionRef":session_ref(&params.session_ref)?}))
}

const SESSION_REF_HELP: &str =
    "sessionRef of the session, exactly as supervisor_list_sessions reported it.";

/// The goal correction tool.
pub(super) fn correct_tool() -> WorkTool {
    WorkTool {
        name: SUPERVISOR_CORRECT_WORK_TOOL,
        action: "correct",
        description: "Send the owner's follow-up to supervisor work that is still running: the hub applies it as a correction of that goal (the worker reads `text` as its correction, and an answer to the worker's question resumes it). Use it, never a second supervisor_submit_work, when a submit was refused SUPERVISOR_GOAL_LIVE or the owner follows up in a thread whose work is still running. Returns the hub's receipt; a refused correction changed nothing.",
        parameters: json!({"type":"object","additionalProperties":false,"required":["goal_id","text"],"properties":{
            "goal_id":{"type":"string","maxLength":MAX_GOAL_ID_CHARS,"description":"goalId of the running goal, from its receipt, the refusal or supervisor_work_status."},
            "text":{"type":"string","maxLength":MAX_REQUIREMENT_CHARS,"description":"The follow-up, as the worker should read it."}}}),
        payload: correct_payload,
    }
}

/// The fleet session tools, in [`SESSION_TOOL_NAMES`] order.
pub(super) fn session_tools() -> Vec<WorkTool> {
    vec![
        WorkTool {
            name: SUPERVISOR_LIST_SESSIONS_TOOL,
            action: "list_sessions",
            description: "List every agent session of the owner's fleet the hub sees: its sessionRef, host, title, cwd, agent, state and any pending prompt (with promptId, options and screenRevision).",
            parameters: json!({"type":"object","additionalProperties":false,"properties":{}}),
            payload: list_payload,
        },
        WorkTool {
            name: SUPERVISOR_READ_SESSION_TOOL,
            action: "read_session",
            description: "Read the last lines of one session's terminal.",
            parameters: json!({"type":"object","additionalProperties":false,"required":["session_ref"],"properties":{
                "session_ref":{"type":"string","maxLength":MAX_SESSION_REF_CHARS,"description":SESSION_REF_HELP},
                "lines":{"type":"integer","minimum":1,"maximum":MAX_READ_LINES,"description":"How many lines (default 40)."}}}),
            payload: read_payload,
        },
        WorkTool {
            name: SUPERVISOR_ANSWER_PROMPT_TOOL,
            action: "answer_prompt",
            description: "Answer a session's pending prompt with one of its options. The hub checks the prompt is still pending and applies its own answer decision; it may refuse and leave the choice to the owner.",
            parameters: json!({"type":"object","additionalProperties":false,"required":["session_ref","prompt_id","option_index"],"properties":{
                "session_ref":{"type":"string","maxLength":MAX_SESSION_REF_CHARS,"description":SESSION_REF_HELP},
                "prompt_id":{"type":"string","maxLength":MAX_PROMPT_ID_CHARS,"description":"promptId of the session's pending prompt."},
                "screen_revision":{"type":"string","maxLength":MAX_SCREEN_REVISION_CHARS,"description":"screenRevision of that prompt, so a stale screen is refused."},
                "option_index":{"type":"integer","minimum":0,"maximum":MAX_OPTION_INDEX,"description":"0-based index into the prompt's options list."}}}),
            payload: answer_payload,
        },
        WorkTool {
            name: SUPERVISOR_SEND_TO_SESSION_TOOL,
            action: "send_to_session",
            description: "Type text into a session and submit it, as the owner would. For running supervisor work use supervisor_correct_work instead.",
            parameters: json!({"type":"object","additionalProperties":false,"required":["session_ref","text"],"properties":{
                "session_ref":{"type":"string","maxLength":MAX_SESSION_REF_CHARS,"description":SESSION_REF_HELP},
                "text":{"type":"string","maxLength":MAX_SEND_CHARS,"description":"Text to submit."}}}),
            payload: send_payload,
        },
        WorkTool {
            name: SUPERVISOR_STOP_SESSION_TOOL,
            action: "stop_session",
            description: "Interrupt a session's running turn (Ctrl-C). The session stays open.",
            parameters: json!({"type":"object","additionalProperties":false,"required":["session_ref"],"properties":{
                "session_ref":{"type":"string","maxLength":MAX_SESSION_REF_CHARS,"description":SESSION_REF_HELP}}}),
            payload: stop_payload,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn correct_sends_the_goal_and_its_follow_up() {
        assert_eq!(
            correct_payload(json!({"goal_id":"g-1","text":" also update the changelog "})).unwrap(),
            json!({"goalId":"g-1","text":"also update the changelog"})
        );
        for invalid in [
            json!({"goal_id":"g-1","text":" "}),
            json!({"goal_id":" ","text":"t"}),
            json!({"goal_id":"../g","text":"t"}),
            json!({"goal_id":"g-1"}),
            json!({"goal_id":"g-1","text":"t","title":"new goal"}),
            json!({"goal_id":"g-1","text":"x".repeat(MAX_REQUIREMENT_CHARS + 1)}),
        ] {
            assert!(correct_payload(invalid.clone()).is_err(), "{invalid}");
        }
    }

    #[test]
    fn session_payloads_match_the_hub() {
        assert_eq!(list_payload(json!({})).unwrap(), json!({}));
        assert_eq!(list_payload(Value::Null).unwrap(), json!({}));
        assert!(list_payload(json!({"host":"mac"})).is_err());
        assert_eq!(
            read_payload(json!({"session_ref":"mac:abc:1"})).unwrap(),
            json!({"sessionRef":"mac:abc:1"})
        );
        assert_eq!(
            read_payload(json!({"session_ref":"https://relay:443/host/m%3A1:s2","lines":80}))
                .unwrap(),
            json!({"sessionRef":"https://relay:443/host/m%3A1:s2","lines":80})
        );
        assert_eq!(
            answer_payload(json!({"session_ref":"mac:s1","prompt_id":"p1","screen_revision":"r7","option_index":0})).unwrap(),
            json!({"sessionRef":"mac:s1","promptId":"p1","screenRevision":"r7","optionIndex":0})
        );
        assert_eq!(
            answer_payload(json!({"session_ref":"mac:s1","prompt_id":"p1","option_index":1}))
                .unwrap(),
            json!({"sessionRef":"mac:s1","promptId":"p1","optionIndex":1})
        );
        assert_eq!(
            send_payload(json!({"session_ref":"mac:s1","text":"continue"})).unwrap(),
            json!({"sessionRef":"mac:s1","text":"continue"})
        );
        assert_eq!(
            stop_payload(json!({"session_ref":"mac:s1"})).unwrap(),
            json!({"sessionRef":"mac:s1"})
        );
        for invalid in [
            read_payload(json!({"session_ref":"nohost"})),
            read_payload(json!({"session_ref":":s"})),
            read_payload(json!({"session_ref":"mac:"})),
            read_payload(json!({"session_ref":"https://relay/no-host:s"})),
            read_payload(json!({"session_ref":"mac:s 1"})),
            read_payload(json!({"session_ref":"mac:s","lines":0})),
            read_payload(json!({"session_ref":"mac:s","lines":401})),
            answer_payload(json!({"session_ref":"mac:s","prompt_id":" ","option_index":0})),
            answer_payload(json!({"session_ref":"mac:s","prompt_id":"p","option_index":100})),
            answer_payload(json!({"session_ref":"mac:s","prompt_id":"p"})),
            send_payload(json!({"session_ref":"mac:s","text":""})),
            send_payload(json!({"session_ref":"mac:s","text":"t","enter":false})),
            stop_payload(json!({"session_ref":"mac:s","force":true})),
        ] {
            assert!(invalid.is_err());
        }
    }
}
