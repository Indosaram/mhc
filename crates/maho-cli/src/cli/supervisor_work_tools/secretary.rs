//! Secretary tools: typed reminders, watches, schedules, job listing/cancelling and calendar
//! reads and proposals, mirrored field-for-field from the Ferryx hub's secretary actions
//! (`secretary/tools.rs` `parse`).
//!
//! Model arguments are snake_case; the hub payload is the camelCase shape the hub parses with
//! unknown fields refused. Times stay as the model wrote them (RFC 3339 or a local wall time):
//! the hub fixes them against its clock and the owner's time zone. A calendar write is never
//! made from here: `calendar_propose_event` stores a proposal and `calendar_decide` relays the
//! owner's decision, which the hub honours only when the owner's own later message names it.
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{WorkTool, bounded, identifier};

pub const SUPERVISOR_REMIND_TOOL: &str = "supervisor_remind";
pub const SUPERVISOR_WATCH_TOOL: &str = "supervisor_watch";
pub const SUPERVISOR_SCHEDULE_TOOL: &str = "supervisor_schedule";
pub const SUPERVISOR_JOBS_TOOL: &str = "supervisor_jobs";
pub const SUPERVISOR_CANCEL_JOB_TOOL: &str = "supervisor_cancel_job";
pub const CALENDAR_LIST_TOOL: &str = "calendar_list";
pub const CALENDAR_PROPOSE_EVENT_TOOL: &str = "calendar_propose_event";
pub const CALENDAR_DECIDE_TOOL: &str = "calendar_decide";
pub const SECRETARY_TOOL_NAMES: [&str; 8] = [
    SUPERVISOR_REMIND_TOOL,
    SUPERVISOR_WATCH_TOOL,
    SUPERVISOR_SCHEDULE_TOOL,
    SUPERVISOR_JOBS_TOOL,
    SUPERVISOR_CANCEL_JOB_TOOL,
    CALENDAR_LIST_TOOL,
    CALENDAR_PROPOSE_EVENT_TOOL,
    CALENDAR_DECIDE_TOOL,
];

const MAX_TEXT: usize = 2_000;
const MAX_TITLE: usize = 200;
const MAX_EVENT_TITLE: usize = 300;
const MAX_TIME: usize = 64;
const MAX_ID: usize = 64;
const MAX_ARGV: usize = 32;
const MAX_ARG_BYTES: usize = 1_024;
const MAX_PATH: usize = 4_096;
const MAX_REQUIREMENTS: usize = 10;
const MAX_REMIND_SECONDS: u64 = 366 * 86_400;
const MIN_POLL_SECS: u64 = 60;
const MAX_POLL_SECS: u64 = 86_400;
const MAX_WATCH_HOURS: u64 = 720;
const MAX_WITHIN_MINUTES: u32 = 1_440;
const MAX_CALENDAR_DAYS: u32 = 31;
const PR_UNTIL: [&str; 5] = ["merged", "closed", "ci_passed", "ci_failed", "ci_finished"];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RemindParams {
    text: String,
    #[serde(default)]
    at: Option<String>,
    #[serde(default)]
    in_seconds: Option<u64>,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum WatchKind {
    Pr,
    Url,
    File,
    Command,
    Mail,
    Calendar,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WatchParams {
    title: String,
    kind: WatchKind,
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    number: Option<u64>,
    #[serde(default)]
    until: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    status: Option<u16>,
    #[serde(default)]
    body_contains: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    argv: Option<Vec<String>>,
    #[serde(default)]
    exit_code: Option<i32>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    within_minutes: Option<u32>,
    #[serde(default)]
    title_contains: Option<String>,
    #[serde(default)]
    every_seconds: Option<u64>,
    #[serde(default)]
    expires_in_hours: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GoalParams {
    title: String,
    requirements: Vec<String>,
    #[serde(default)]
    project: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScheduleParams {
    title: String,
    cron: String,
    #[serde(default)]
    timezone: Option<String>,
    #[serde(default)]
    post: Option<String>,
    #[serde(default)]
    goal: Option<GoalParams>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JobsParams {
    #[serde(default)]
    include_finished: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelJobParams {
    job_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CalendarListParams {
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    days: Option<u32>,
    #[serde(default)]
    free_busy: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProposeEventParams {
    title: String,
    start: String,
    end: String,
    #[serde(default)]
    all_day: bool,
    #[serde(default)]
    location: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    connection_id: Option<String>,
}

#[derive(Clone, Copy, Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
enum Decision {
    Approve,
    Decline,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DecideParams {
    proposal_id: String,
    decision: Decision,
}

fn parse_params<T: for<'de> Deserialize<'de>>(params: Value) -> Result<T, String> {
    let params = if params.is_null() { json!({}) } else { params };
    serde_json::from_value(params).map_err(|error| error.to_string())
}

/// An optional text field: absent or blank is omitted, anything else is bounded.
fn optional(
    payload: &mut Map<String, Value>,
    key: &str,
    field: &str,
    value: Option<String>,
    max: usize,
) -> Result<(), String> {
    if let Some(value) = value.filter(|value| !value.trim().is_empty()) {
        payload.insert(key.to_owned(), json!(bounded(field, &value, max)?));
    }
    Ok(())
}

fn absolute(field: &str, value: &str) -> Result<String, String> {
    let value = bounded(field, value, MAX_PATH)?;
    if std::path::Path::new(&value).is_absolute() {
        Ok(value)
    } else {
        Err(format!("{field} must be an absolute path"))
    }
}

fn remind_payload(params: Value) -> Result<Value, String> {
    let params: RemindParams = parse_params(params)?;
    let mut payload = Map::new();
    payload.insert(
        "text".into(),
        json!(bounded("text", &params.text, MAX_TEXT)?),
    );
    let at = params.at.filter(|at| !at.trim().is_empty());
    match (at, params.in_seconds) {
        (Some(_), Some(_)) => return Err("give either at or in_seconds, not both".into()),
        (None, None) => return Err("a reminder needs at or in_seconds".into()),
        (Some(at), None) => {
            payload.insert("at".into(), json!(bounded("at", &at, MAX_TIME)?));
        }
        (None, Some(seconds)) => {
            if !(1..=MAX_REMIND_SECONDS).contains(&seconds) {
                return Err(format!("in_seconds must be 1 to {MAX_REMIND_SECONDS}"));
            }
            payload.insert("inSeconds".into(), json!(seconds));
        }
    }
    Ok(Value::Object(payload))
}

/// The model-facing fields of one watch kind, by their snake_case argument names.
fn watch_fields(kind: WatchKind) -> &'static [&'static str] {
    match kind {
        WatchKind::Pr => &["repo", "number", "until"],
        WatchKind::Url => &["url", "status", "body_contains"],
        WatchKind::File => &["path"],
        WatchKind::Command => &["argv", "exit_code", "cwd"],
        WatchKind::Mail => &["from"],
        WatchKind::Calendar => &["within_minutes", "title_contains"],
    }
}

fn watch_payload(params: Value) -> Result<Value, String> {
    let params: WatchParams = parse_params(params)?;
    let kind = params.kind;
    let given = [
        ("repo", params.repo.is_some()),
        ("number", params.number.is_some()),
        ("until", params.until.is_some()),
        ("url", params.url.is_some()),
        ("status", params.status.is_some()),
        ("body_contains", params.body_contains.is_some()),
        ("path", params.path.is_some()),
        ("argv", params.argv.is_some()),
        ("exit_code", params.exit_code.is_some()),
        ("cwd", params.cwd.is_some()),
        ("from", params.from.is_some()),
        ("within_minutes", params.within_minutes.is_some()),
        ("title_contains", params.title_contains.is_some()),
    ];
    if let Some((stray, _)) = given
        .iter()
        .find(|(name, present)| *present && !watch_fields(kind).contains(name))
    {
        return Err(format!("{stray} does not apply to this watch kind"));
    }
    let mut payload = Map::new();
    payload.insert(
        "title".into(),
        json!(bounded("title", &params.title, MAX_TITLE)?),
    );
    match kind {
        WatchKind::Pr => {
            let repo = params.repo.unwrap_or_default();
            let repo = repo.trim();
            let valid_repo = repo.split('/').count() == 2
                && repo.split('/').all(|part| {
                    !part.is_empty()
                        && part
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                });
            if !valid_repo {
                return Err("repo must be owner/name".into());
            }
            let number = params
                .number
                .filter(|number| *number > 0)
                .ok_or("number must be the pull request number")?;
            let until = params.until.as_deref().map_or("merged", str::trim);
            if !PR_UNTIL.contains(&until) {
                return Err(
                    "until must be merged, closed, ci_passed, ci_failed or ci_finished".into(),
                );
            }
            payload.insert("kind".into(), json!("pr"));
            payload.insert("repo".into(), json!(repo));
            payload.insert("number".into(), json!(number));
            payload.insert("until".into(), json!(until));
        }
        WatchKind::Url => {
            let url = super::checks::http_url("url", &params.url.unwrap_or_default())?;
            if let Some(status) = params.status
                && !(100..=599).contains(&status)
            {
                return Err("status must be an HTTP status code".into());
            }
            payload.insert("kind".into(), json!("url"));
            payload.insert("url".into(), json!(url));
            if let Some(status) = params.status {
                payload.insert("status".into(), json!(status));
            }
            optional(
                &mut payload,
                "bodyContains",
                "body_contains",
                params.body_contains,
                500,
            )?;
            if params.status.is_none() && !payload.contains_key("bodyContains") {
                return Err("a url watch needs status, body_contains or both".into());
            }
        }
        WatchKind::File => {
            payload.insert("kind".into(), json!("file"));
            payload.insert(
                "path".into(),
                json!(absolute("path", &params.path.unwrap_or_default())?),
            );
        }
        WatchKind::Command => {
            let argv = params.argv.unwrap_or_default();
            if argv.is_empty() || argv.len() > MAX_ARGV {
                return Err(format!("argv needs 1 to {MAX_ARGV} words"));
            }
            if argv[0].trim().is_empty() {
                return Err("argv[0] must name a program".into());
            }
            if argv
                .iter()
                .any(|arg| arg.len() > MAX_ARG_BYTES || arg.contains('\0'))
            {
                return Err(format!(
                    "every argv word must be at most {MAX_ARG_BYTES} bytes"
                ));
            }
            payload.insert("kind".into(), json!("command"));
            payload.insert("argv".into(), json!(argv));
            payload.insert("exitCode".into(), json!(params.exit_code.unwrap_or(0)));
            if let Some(cwd) = params.cwd.filter(|cwd| !cwd.trim().is_empty()) {
                payload.insert("cwd".into(), json!(absolute("cwd", &cwd)?));
            }
        }
        WatchKind::Mail => {
            payload.insert("kind".into(), json!("mail"));
            payload.insert(
                "from".into(),
                json!(bounded("from", &params.from.unwrap_or_default(), 200)?),
            );
        }
        WatchKind::Calendar => {
            let within = params.within_minutes.unwrap_or(15);
            if !(1..=MAX_WITHIN_MINUTES).contains(&within) {
                return Err(format!("within_minutes must be 1 to {MAX_WITHIN_MINUTES}"));
            }
            payload.insert("kind".into(), json!("calendar"));
            payload.insert("withinMinutes".into(), json!(within));
            optional(
                &mut payload,
                "titleContains",
                "title_contains",
                params.title_contains,
                200,
            )?;
        }
    }
    if let Some(every) = params.every_seconds {
        if !(MIN_POLL_SECS..=MAX_POLL_SECS).contains(&every) {
            return Err(format!(
                "every_seconds must be {MIN_POLL_SECS} to {MAX_POLL_SECS}"
            ));
        }
        payload.insert("everySeconds".into(), json!(every));
    }
    if let Some(hours) = params.expires_in_hours {
        if !(1..=MAX_WATCH_HOURS).contains(&hours) {
            return Err(format!("expires_in_hours must be 1 to {MAX_WATCH_HOURS}"));
        }
        payload.insert("expiresInHours".into(), json!(hours));
    }
    Ok(Value::Object(payload))
}

fn schedule_payload(params: Value) -> Result<Value, String> {
    let params: ScheduleParams = parse_params(params)?;
    let mut payload = Map::new();
    payload.insert(
        "title".into(),
        json!(bounded("title", &params.title, MAX_TITLE)?),
    );
    let cron = bounded("cron", &params.cron, 200)?;
    if cron.starts_with("once:") || !(5..=7).contains(&cron.split_whitespace().count()) {
        return Err(
            "cron must be a cron expression of five to seven fields; use supervisor_remind for a one-shot"
                .into(),
        );
    }
    payload.insert("cron".into(), json!(cron));
    optional(&mut payload, "timezone", "timezone", params.timezone, 64)?;
    match (params.post, params.goal) {
        (Some(_), Some(_)) => return Err("give either post or goal, not both".into()),
        (None, None) => return Err("a scheduled job needs post or goal".into()),
        (Some(post), None) => {
            payload.insert("post".into(), json!(bounded("post", &post, MAX_TEXT)?));
        }
        (None, Some(goal)) => {
            if goal.requirements.is_empty() || goal.requirements.len() > MAX_REQUIREMENTS {
                return Err(format!(
                    "goal.requirements needs 1 to {MAX_REQUIREMENTS} checkable requirements"
                ));
            }
            let requirements = goal
                .requirements
                .iter()
                .map(|text| bounded("goal.requirements[]", text, MAX_TEXT))
                .collect::<Result<Vec<_>, _>>()?;
            let mut goal_payload = Map::new();
            goal_payload.insert(
                "title".into(),
                json!(bounded("goal.title", &goal.title, MAX_TITLE)?),
            );
            goal_payload.insert("requirements".into(), json!(requirements));
            optional(
                &mut goal_payload,
                "project",
                "goal.project",
                goal.project,
                200,
            )?;
            payload.insert("goal".into(), Value::Object(goal_payload));
        }
    }
    Ok(Value::Object(payload))
}

fn jobs_payload(params: Value) -> Result<Value, String> {
    let params: JobsParams = parse_params(params)?;
    Ok(json!({"includeFinished":params.include_finished}))
}

fn cancel_job_payload(params: Value) -> Result<Value, String> {
    let params: CancelJobParams = parse_params(params)?;
    Ok(json!({"jobId":identifier("job_id", &params.job_id, MAX_ID)?}))
}

fn calendar_list_payload(params: Value) -> Result<Value, String> {
    let params: CalendarListParams = parse_params(params)?;
    let mut payload = Map::new();
    optional(&mut payload, "from", "from", params.from, MAX_TIME)?;
    if let Some(days) = params.days {
        if !(1..=MAX_CALENDAR_DAYS).contains(&days) {
            return Err(format!("days must be 1 to {MAX_CALENDAR_DAYS}"));
        }
        payload.insert("days".into(), json!(days));
    }
    payload.insert("freeBusy".into(), json!(params.free_busy));
    Ok(Value::Object(payload))
}

fn propose_event_payload(params: Value) -> Result<Value, String> {
    let params: ProposeEventParams = parse_params(params)?;
    let mut payload = Map::new();
    payload.insert(
        "title".into(),
        json!(bounded("title", &params.title, MAX_EVENT_TITLE)?),
    );
    payload.insert(
        "start".into(),
        json!(bounded("start", &params.start, MAX_TIME)?),
    );
    payload.insert("end".into(), json!(bounded("end", &params.end, MAX_TIME)?));
    payload.insert("allDay".into(), json!(params.all_day));
    optional(&mut payload, "location", "location", params.location, 500)?;
    optional(
        &mut payload,
        "description",
        "description",
        params.description,
        MAX_TEXT,
    )?;
    if let Some(connection) = params.connection_id.filter(|id| !id.trim().is_empty()) {
        payload.insert(
            "connectionId".into(),
            json!(identifier("connection_id", &connection, MAX_ID)?),
        );
    }
    Ok(Value::Object(payload))
}

fn decide_payload(params: Value) -> Result<Value, String> {
    let params: DecideParams = parse_params(params)?;
    Ok(json!({
        "proposalId":identifier("proposal_id", &params.proposal_id, MAX_ID)?,
        "decision":params.decision,
    }))
}

const TIME_HELP: &str =
    "RFC 3339 (2026-12-10T09:00:00+09:00) or the owner's local wall time (2026-12-10 09:00).";

/// The secretary tools, in [`SECRETARY_TOOL_NAMES`] order.
pub(super) fn secretary_tools() -> Vec<WorkTool> {
    vec![
        WorkTool {
            name: SUPERVISOR_REMIND_TOOL,
            action: "remind",
            description: "Set a one-shot reminder the hub posts in this conversation. Give `text` and exactly one of `at` (a time) or `in_seconds` (a delay). Returns the stored job (its jobId and due time); reply with one line saying what and when.",
            parameters: json!({"type":"object","additionalProperties":false,"required":["text"],"properties":{
                "text":{"type":"string","maxLength":MAX_TEXT,"description":"What to remind the owner of."},
                "at":{"type":"string","maxLength":MAX_TIME,"description":format!("When, as {TIME_HELP} Not with in_seconds.")},
                "in_seconds":{"type":"integer","minimum":1,"maximum":MAX_REMIND_SECONDS,"description":"Delay from now in seconds. Not with at."}}}),
            payload: remind_payload,
        },
        WorkTool {
            name: SUPERVISOR_WATCH_TOOL,
            action: "watch",
            description: "Have the hub watch a condition on its own timer and tell the owner once when it holds (a calendar watch announces each upcoming event until it expires). Give `title`, `kind` and only that kind's fields: pr (repo owner/name, number, until merged|closed|ci_passed|ci_failed|ci_finished, default merged); url (url, status and/or body_contains); file (absolute path; fires when it changes); command (argv run without a shell, exit_code default 0, optional absolute cwd); mail (from); calendar (within_minutes default 15, optional title_contains). Optional every_seconds poll interval and expires_in_hours.",
            parameters: json!({"type":"object","additionalProperties":false,"required":["title","kind"],"properties":{
                "title":{"type":"string","maxLength":MAX_TITLE,"description":"Short name of the watch."},
                "kind":{"type":"string","enum":["pr","url","file","command","mail","calendar"]},
                "repo":{"type":"string","description":"pr: owner/name."},
                "number":{"type":"integer","minimum":1,"description":"pr: pull request number."},
                "until":{"type":"string","enum":PR_UNTIL,"description":"pr: what to wait for (default merged)."},
                "url":{"type":"string","description":"url: http(s) URL."},
                "status":{"type":"integer","minimum":100,"maximum":599,"description":"url: status code that fires the watch."},
                "body_contains":{"type":"string","maxLength":500,"description":"url: text the body must contain."},
                "path":{"type":"string","maxLength":MAX_PATH,"description":"file: absolute path."},
                "argv":{"type":"array","minItems":1,"maxItems":MAX_ARGV,"items":{"type":"string"},"description":"command: program and arguments; no shell."},
                "exit_code":{"type":"integer","description":"command: exit code that fires the watch (default 0)."},
                "cwd":{"type":"string","maxLength":MAX_PATH,"description":"command: absolute working directory."},
                "from":{"type":"string","maxLength":200,"description":"mail: sender address or name."},
                "within_minutes":{"type":"integer","minimum":1,"maximum":MAX_WITHIN_MINUTES,"description":"calendar: announce events starting within this many minutes (default 15)."},
                "title_contains":{"type":"string","maxLength":200,"description":"calendar: only events whose title contains this."},
                "every_seconds":{"type":"integer","minimum":MIN_POLL_SECS,"maximum":MAX_POLL_SECS,"description":"Poll interval (default 300)."},
                "expires_in_hours":{"type":"integer","minimum":1,"maximum":MAX_WATCH_HOURS,"description":"Give up after this many hours (default 168)."}}}),
            payload: watch_payload,
        },
        WorkTool {
            name: SUPERVISOR_SCHEDULE_TOOL,
            action: "schedule",
            description: "Schedule a recurring job by cron. At each run it either posts `post` in this conversation or admits `goal` as supervisor work for the owner. Use supervisor_remind for a one-shot. Returns the stored job and its next run.",
            parameters: json!({"type":"object","additionalProperties":false,"required":["title","cron"],"properties":{
                "title":{"type":"string","maxLength":MAX_TITLE,"description":"Short name of the job."},
                "cron":{"type":"string","maxLength":200,"description":"Cron expression of five to seven fields, e.g. `0 9 * * 1-5`."},
                "timezone":{"type":"string","maxLength":64,"description":"IANA time zone of the cron (default the owner's)."},
                "post":{"type":"string","maxLength":MAX_TEXT,"description":"Message to post at each run. Not with goal."},
                "goal":{"type":"object","additionalProperties":false,"required":["title","requirements"],"description":"Work to admit at each run. Not with post.","properties":{
                    "title":{"type":"string","maxLength":MAX_TITLE},
                    "requirements":{"type":"array","minItems":1,"maxItems":MAX_REQUIREMENTS,"items":{"type":"string","maxLength":MAX_TEXT},"description":"Checkable requirements."},
                    "project":{"type":"string","maxLength":200,"description":"Project name the work belongs to."}}}}}),
            payload: schedule_payload,
        },
        WorkTool {
            name: SUPERVISOR_JOBS_TOOL,
            action: "list_jobs",
            description: "List the owner's reminders, watches, schedules and calendar proposals with their jobIds and state.",
            parameters: json!({"type":"object","additionalProperties":false,"properties":{
                "include_finished":{"type":"boolean","description":"Also list fired, expired and cancelled jobs (default false)."}}}),
            payload: jobs_payload,
        },
        WorkTool {
            name: SUPERVISOR_CANCEL_JOB_TOOL,
            action: "cancel_job",
            description: "Cancel one of the owner's reminders, watches, schedules or calendar proposals by the jobId supervisor_jobs listed.",
            parameters: json!({"type":"object","additionalProperties":false,"required":["job_id"],"properties":{
                "job_id":{"type":"string","maxLength":MAX_ID,"description":"jobId from supervisor_jobs."}}}),
            payload: cancel_job_payload,
        },
        WorkTool {
            name: CALENDAR_LIST_TOOL,
            action: "calendar_list",
            description: "Read the owner's connected calendars: events (or only busy times) from `from` for `days` days. Answer from what it returns.",
            parameters: json!({"type":"object","additionalProperties":false,"properties":{
                "from":{"type":"string","maxLength":MAX_TIME,"description":format!("Start, as {TIME_HELP} Default now.")},
                "days":{"type":"integer","minimum":1,"maximum":MAX_CALENDAR_DAYS,"description":"How many days to read."},
                "free_busy":{"type":"boolean","description":"Only busy times, no event details (default false)."}}}),
            payload: calendar_list_payload,
        },
        WorkTool {
            name: CALENDAR_PROPOSE_EVENT_TOOL,
            action: "calendar_propose_event",
            description: "Propose a calendar event. Nothing is written: the hub stores a proposal and returns its proposalId. Show the owner the event and ask him to approve it by replying with that id.",
            parameters: json!({"type":"object","additionalProperties":false,"required":["title","start","end"],"properties":{
                "title":{"type":"string","maxLength":MAX_EVENT_TITLE},
                "start":{"type":"string","maxLength":MAX_TIME,"description":format!("Start, as {TIME_HELP} A date (2026-12-10) for an all-day event.")},
                "end":{"type":"string","maxLength":MAX_TIME,"description":"End, in the same form as start."},
                "all_day":{"type":"boolean","description":"All-day event (default false)."},
                "location":{"type":"string","maxLength":500},
                "description":{"type":"string","maxLength":MAX_TEXT},
                "connection_id":{"type":"string","maxLength":MAX_ID,"description":"Calendar connection to write to; default the owner's writable one."}}}),
            payload: propose_event_payload,
        },
        WorkTool {
            name: CALENDAR_DECIDE_TOOL,
            action: "calendar_decide",
            description: "Relay the owner's decision on a calendar proposal. Call it only after the owner's own later message names the proposalId and says approve or decline; never decide on his behalf. The hub writes the event only when that message names the id.",
            parameters: json!({"type":"object","additionalProperties":false,"required":["proposal_id","decision"],"properties":{
                "proposal_id":{"type":"string","maxLength":MAX_ID,"description":"proposalId from calendar_propose_event."},
                "decision":{"type":"string","enum":["approve","decline"]}}}),
            payload: decide_payload,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remind_needs_exactly_one_time() {
        assert_eq!(
            remind_payload(json!({"text":" call mom ","at":"2026-12-10 09:00"})).unwrap(),
            json!({"text":"call mom","at":"2026-12-10 09:00"})
        );
        assert_eq!(
            remind_payload(json!({"text":"stretch","in_seconds":600})).unwrap(),
            json!({"text":"stretch","inSeconds":600})
        );
        for invalid in [
            json!({"text":"x"}),
            json!({"text":"x","at":"2026-12-10","in_seconds":5}),
            json!({"text":"x","in_seconds":0}),
            json!({"text":"","in_seconds":5}),
            json!({"text":"x","in_seconds":5,"channel":"C1"}),
        ] {
            assert!(remind_payload(invalid.clone()).is_err(), "{invalid}");
        }
    }

    #[test]
    fn watch_kinds_take_only_their_fields() {
        assert_eq!(
            watch_payload(
                json!({"title":"PR","kind":"pr","repo":"acme/app","number":12,"every_seconds":120})
            )
            .unwrap(),
            json!({"title":"PR","kind":"pr","repo":"acme/app","number":12,"until":"merged","everySeconds":120})
        );
        assert_eq!(
            watch_payload(json!({"title":"up","kind":"url","url":"https://example.com/health","status":200,"body_contains":"ok","expires_in_hours":24})).unwrap(),
            json!({"title":"up","kind":"url","url":"https://example.com/health","status":200,"bodyContains":"ok","expiresInHours":24})
        );
        let root = if cfg!(windows) { "C:\\work" } else { "/work" };
        assert_eq!(
            watch_payload(
                json!({"title":"build","kind":"command","argv":["make","check"],"cwd":root})
            )
            .unwrap(),
            json!({"title":"build","kind":"command","argv":["make","check"],"exitCode":0,"cwd":root})
        );
        assert_eq!(
            watch_payload(json!({"title":"cal","kind":"calendar","title_contains":"standup"}))
                .unwrap(),
            json!({"title":"cal","kind":"calendar","withinMinutes":15,"titleContains":"standup"})
        );
        assert_eq!(
            watch_payload(json!({"title":"boss","kind":"mail","from":"boss@example.com"})).unwrap(),
            json!({"title":"boss","kind":"mail","from":"boss@example.com"})
        );
        for invalid in [
            json!({"title":"x","kind":"pr","repo":"acme","number":1}),
            json!({"title":"x","kind":"pr","repo":"acme/app","number":1,"url":"https://x.y"}),
            json!({"title":"x","kind":"pr","repo":"acme/app","number":1,"until":"approved"}),
            json!({"title":"x","kind":"url","url":"ftp://x.y","status":200}),
            json!({"title":"x","kind":"url","url":"https://x.y"}),
            json!({"title":"x","kind":"file","path":"relative/file"}),
            json!({"title":"x","kind":"command","argv":[]}),
            json!({"title":"x","kind":"command","argv":["make"],"cwd":"rel"}),
            json!({"title":"x","kind":"shell","argv":["make"]}),
            json!({"title":"x","kind":"mail","from":"a","every_seconds":10}),
            json!({"title":"x","kind":"mail","from":"a","expires_in_hours":721}),
            json!({"title":"x","kind":"calendar","within_minutes":0}),
        ] {
            assert!(watch_payload(invalid.clone()).is_err(), "{invalid}");
        }
    }

    #[test]
    fn schedule_posts_or_admits_a_goal() {
        assert_eq!(
            schedule_payload(json!({"title":"standup","cron":"0 9 * * 1-5","timezone":"Asia/Seoul","post":"standup time"})).unwrap(),
            json!({"title":"standup","cron":"0 9 * * 1-5","timezone":"Asia/Seoul","post":"standup time"})
        );
        assert_eq!(
            schedule_payload(json!({"title":"deps","cron":"0 3 * * 1","goal":{"title":"bump deps","requirements":["cargo test passes"],"project":"ferryx"}})).unwrap(),
            json!({"title":"deps","cron":"0 3 * * 1","goal":{"title":"bump deps","requirements":["cargo test passes"],"project":"ferryx"}})
        );
        for invalid in [
            json!({"title":"x","cron":"once:2026-12-10","post":"p"}),
            json!({"title":"x","cron":"* * *","post":"p"}),
            json!({"title":"x","cron":"0 9 * * *"}),
            json!({"title":"x","cron":"0 9 * * *","post":"p","goal":{"title":"g","requirements":["r"]}}),
            json!({"title":"x","cron":"0 9 * * *","goal":{"title":"g","requirements":[]}}),
            json!({"title":"x","cron":"0 9 * * *","goal":{"title":"g","requirements":["r"],"cwd":"/"}}),
        ] {
            assert!(schedule_payload(invalid.clone()).is_err(), "{invalid}");
        }
    }

    #[test]
    fn jobs_cancel_and_calendar_payloads_match_the_hub() {
        assert_eq!(
            jobs_payload(json!({})).unwrap(),
            json!({"includeFinished":false})
        );
        assert_eq!(
            jobs_payload(json!({"include_finished":true})).unwrap(),
            json!({"includeFinished":true})
        );
        assert_eq!(
            cancel_job_payload(json!({"job_id":"rem-0a1b2c3d4e"})).unwrap(),
            json!({"jobId":"rem-0a1b2c3d4e"})
        );
        assert!(cancel_job_payload(json!({"job_id":"../x"})).is_err());
        assert_eq!(
            calendar_list_payload(json!({})).unwrap(),
            json!({"freeBusy":false})
        );
        assert_eq!(
            calendar_list_payload(json!({"from":"2026-12-10","days":7,"free_busy":true})).unwrap(),
            json!({"from":"2026-12-10","days":7,"freeBusy":true})
        );
        assert!(calendar_list_payload(json!({"days":32})).is_err());
        assert_eq!(
            propose_event_payload(json!({"title":"Lunch","start":"2026-12-11 12:00","end":"2026-12-11 13:00","location":"Cafe"})).unwrap(),
            json!({"title":"Lunch","start":"2026-12-11 12:00","end":"2026-12-11 13:00","allDay":false,"location":"Cafe"})
        );
        assert!(propose_event_payload(json!({"title":"x","start":"s"})).is_err());
        assert_eq!(
            decide_payload(json!({"proposal_id":"cal-0a1b2c3d4e","decision":"approve"})).unwrap(),
            json!({"proposalId":"cal-0a1b2c3d4e","decision":"approve"})
        );
        assert!(decide_payload(json!({"proposal_id":"cal-1","decision":"maybe"})).is_err());
    }
}
