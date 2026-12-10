//! External RPC surface of the delegation tools (task-integration.md §17): `omo.task.send`,
//! `omo.task.cancel`, `omo.task.output`, the `omo.task.updated` event and
//! `omo.modelRouting.resolve`. Method, event, field and error names and the numeric bounds are
//! interface facts kept for external clients (desktop, ferryx).
use crate::agents::{DEFAULT_AGENT, Discovery};
use crate::control::{self, Caller, Outcome};
use crate::isolation::TaskObserver;
use crate::manager::TaskManager;
use crate::models::{
    CatalogModel, ModelContext, ModelRequest, category_names, choose_model, exclude_patterns,
    excluded_by, inherit_fast_tier, is_available, listed_candidates,
};
use crate::record::{StateDir, TaskRecord};
use crate::transport::slice_utf16_bounded;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const TASK_SEND: &str = "omo.task.send";
pub const TASK_CANCEL: &str = "omo.task.cancel";
pub const TASK_OUTPUT: &str = "omo.task.output";
pub const TASK_UPDATED: &str = "omo.task.updated";
pub const MODEL_ROUTING: &str = "omo.modelRouting.resolve";

/// Snapshots per `omo.task.updated` event.
pub const MAX_SNAPSHOTS: usize = 256;
/// Longest string in a snapshot or output, in UTF-16 code units.
pub const MAX_TEXT_UNITS: usize = 32_000;
/// Longest `omo.task.cancel` reason, in characters.
pub const MAX_REASON_CHARS: usize = 2_000;
pub const DEFAULT_TAIL_LINES: u64 = 40;
pub const MAX_TAIL_LINES: u64 = 1_000;

/// Emits one RPC event (`name`, payload).
pub type Emitter = Arc<dyn Fn(&str, &Value) + Send + Sync>;

/// The `omo.task.*` error shape.
pub fn task_error(kind: &str, reason: impl Into<String>) -> Value {
    json!({"kind": kind, "reason": reason.into()})
}

fn capped(text: &str) -> (String, bool) {
    let (slice, _) = slice_utf16_bounded(text, MAX_TEXT_UNITS);
    (slice.to_owned(), slice.len() < text.len())
}

fn capped_value(value: &Value) -> Value {
    match value {
        Value::String(text) => Value::String(capped(text).0),
        other => other.clone(),
    }
}

/// Record fields a snapshot carries (`task_id` and `category` are derived).
const SNAPSHOT_FIELDS: &[&str] = &[
    "name",
    "description",
    "task_summary",
    "agent",
    "model",
    "status",
    "background",
    "pid",
    "runs",
    "started_at_ms",
    "finished_at_ms",
    "cost_usd",
    "turns",
    "tool_calls",
    "activity",
    "error",
];

/// The category a record's model was chosen by (`category:<name>` model source).
fn category_of(model_source: &str) -> Option<&str> {
    let rest = model_source.strip_prefix("category:")?;
    rest.split(" (").next().filter(|name| !name.is_empty())
}

/// One task as RPC clients see it; absent fields are omitted, strings are capped.
pub fn snapshot(record: &TaskRecord) -> Value {
    let raw = serde_json::to_value(record).unwrap_or(Value::Null);
    let mut out = Map::new();
    out.insert("task_id".into(), Value::String(record.id.clone()));
    for field in SNAPSHOT_FIELDS {
        if let Some(value) = raw.get(*field).filter(|value| !value.is_null()) {
            out.insert((*field).to_owned(), capped_value(value));
        }
    }
    if let Some(category) = category_of(&record.model_source) {
        out.insert("category".into(), Value::String(category.to_owned()));
    }
    Value::Object(out)
}

fn owned_by(record: &TaskRecord, session: &str) -> bool {
    record
        .owner_session
        .as_deref()
        .is_none_or(|owner| owner == session)
}

/// The `omo.task.updated` payload for `session`'s tasks: active ones first (most recent first),
/// then the most recently settled, at most [`MAX_SNAPSHOTS`].
pub fn updated_payload(session: &str, records: &[TaskRecord]) -> Value {
    let owned: Vec<&TaskRecord> = records
        .iter()
        .filter(|record| owned_by(record, session))
        .collect();
    let (mut active, mut settled): (Vec<&TaskRecord>, Vec<&TaskRecord>) = owned
        .iter()
        .copied()
        .partition(|record| record.status.is_active());
    active.sort_by(|a, b| b.started_at_ms.cmp(&a.started_at_ms).then(b.id.cmp(&a.id)));
    settled.sort_by(|a, b| {
        let at = |record: &TaskRecord| record.finished_at_ms.unwrap_or(record.started_at_ms);
        at(b).cmp(&at(a)).then(b.id.cmp(&a.id))
    });
    let tasks: Vec<Value> = active
        .into_iter()
        .chain(settled)
        .take(MAX_SNAPSHOTS)
        .map(snapshot)
        .collect();
    let mut payload = json!({"parent_session_id": session, "tasks": tasks});
    if owned.len() > MAX_SNAPSHOTS {
        payload["truncated_tasks"] = json!(owned.len() - MAX_SNAPSHOTS);
    }
    payload
}

struct Sink {
    emit: Emitter,
    last: Option<Value>,
}

/// Event sinks per task state directory (one per parent session), rebound by each session load.
static SINKS: Mutex<Option<HashMap<PathBuf, Sink>>> = Mutex::new(None);

fn sinks() -> std::sync::MutexGuard<'static, Option<HashMap<PathBuf, Sink>>> {
    SINKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Routes `omo.task.updated` events of the state directory `root` to `emit` (the last published
/// payload is kept, so a reload does not repeat it).
pub fn bind_updates(root: &Path, emit: Emitter) {
    let mut sinks = sinks();
    let sinks = sinks.get_or_insert_with(HashMap::new);
    match sinks.get_mut(root) {
        Some(sink) => sink.emit = emit,
        None => {
            sinks.insert(root.to_path_buf(), Sink { emit, last: None });
        }
    }
}

/// Emits `omo.task.updated` for `session`'s tasks in `state` unless the payload equals the last
/// one published for that directory. Returns whether an event was emitted.
pub fn publish_updates(state: &StateDir, session: &str) -> bool {
    let payload = updated_payload(session, &state.load_all());
    let emit = {
        let mut sinks = sinks();
        let Some(sink) = sinks.as_mut().and_then(|sinks| sinks.get_mut(&state.root)) else {
            return false;
        };
        if sink.last.as_ref() == Some(&payload) {
            return false;
        }
        sink.last = Some(payload.clone());
        Arc::clone(&sink.emit)
    };
    emit(TASK_UPDATED, &payload);
    true
}

/// Publishes `omo.task.updated` when a task of the session starts or settles.
pub struct UpdateObserver {
    pub session: String,
}

impl TaskObserver for UpdateObserver {
    fn started_in(&self, _record: &TaskRecord, state: &StateDir) {
        publish_updates(state, &self.session);
    }
    fn finished_in(&self, _record: &TaskRecord, state: &StateDir) {
        publish_updates(state, &self.session);
    }
}

/// The session's own task `id` (by id or name); `None` for an unknown task or another session's.
fn own_task(manager: &TaskManager, session: &str, id: &str) -> Option<TaskRecord> {
    control::resolve(manager, id).filter(|record| owned_by(record, session))
}

fn outcome_value(outcome: Outcome) -> Value {
    match outcome.kind {
        "invalid_arguments" => task_error("invalid_arguments", outcome.text),
        "not_found" | "scope_denied" => task_error("not_found", outcome.text),
        _ => outcome.details,
    }
}

fn str_field<'a>(data: &'a Value, key: &str) -> Option<&'a str> {
    data.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// `omo.task.send`: `{to, message}` → the `task_send` outcome details.
pub fn handle_send(manager: &Arc<TaskManager>, caller: &Caller, data: &Value) -> Value {
    let Some(to) = str_field(data, "to") else {
        return task_error("invalid_arguments", "`to` must name a task id or name");
    };
    let Some(message) = data.get("message").and_then(Value::as_str) else {
        return task_error("invalid_arguments", "`message` must be a string");
    };
    if own_task(manager, &caller.session_id, to).is_none() {
        if let Err(outcome) = control::check_message(message) {
            return outcome_value(outcome);
        }
        return task_error("not_found", format!("No task \"{to}\" in this session"));
    }
    outcome_value(control::send(manager, caller, to, message, false))
}

/// `omo.task.cancel`: `{task_id, reason?}` → the `task_cancel` outcome details.
pub async fn handle_cancel(manager: &Arc<TaskManager>, caller: &Caller, data: &Value) -> Value {
    let Some(id) = str_field(data, "task_id") else {
        return task_error("invalid_arguments", "`task_id` is required");
    };
    let reason = match data.get("reason") {
        None | Some(Value::Null) => None,
        Some(Value::String(reason)) if reason.chars().count() <= MAX_REASON_CHARS => {
            Some(reason.as_str())
        }
        Some(Value::String(_)) => {
            return task_error(
                "invalid_arguments",
                format!("`reason` is longer than {MAX_REASON_CHARS} characters"),
            );
        }
        Some(_) => return task_error("invalid_arguments", "`reason` must be a string"),
    };
    if own_task(manager, &caller.session_id, id).is_none() {
        return task_error("not_found", format!("No task \"{id}\" in this session"));
    }
    outcome_value(control::cancel(manager, caller, id, reason).await)
}

fn last_lines(text: &str, count: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(count)..].join("\n")
}

/// `omo.task.output`: `{task_id, mode?, tail_lines?}` → `{task, output?, output_truncated?}`.
pub fn handle_output(manager: &TaskManager, session: &str, data: &Value) -> Value {
    let Some(id) = str_field(data, "task_id") else {
        return task_error("invalid_arguments", "`task_id` is required");
    };
    let mode = match data.get("mode") {
        None | Some(Value::Null) => "status",
        Some(Value::String(mode)) if ["status", "tail", "full"].contains(&mode.as_str()) => {
            mode.as_str()
        }
        Some(_) => {
            return task_error(
                "invalid_arguments",
                "`mode` must be \"status\", \"tail\" or \"full\"",
            );
        }
    };
    let tail_lines = match data.get("tail_lines") {
        None | Some(Value::Null) => DEFAULT_TAIL_LINES,
        Some(value) => match value.as_u64().filter(|n| (1..=MAX_TAIL_LINES).contains(n)) {
            Some(n) => n,
            None => {
                return task_error(
                    "invalid_arguments",
                    format!("`tail_lines` must be an integer from 1 to {MAX_TAIL_LINES}"),
                );
            }
        },
    };
    let Some(record) = own_task(manager, session, id) else {
        return task_error("not_found", format!("No task \"{id}\" in this session"));
    };
    let mut response = json!({"task": snapshot(&record)});
    let state = manager.state();
    let text = match mode {
        "tail" => {
            let source = if record.status.is_active() {
                std::fs::read_to_string(state.log_path(&record.id)).unwrap_or_default()
            } else {
                state.read_output(&record.id)
            };
            Some(last_lines(
                &source,
                usize::try_from(tail_lines).unwrap_or(usize::MAX),
            ))
        }
        "full" => Some(manager.result_text(&record.id).unwrap_or_default()),
        _ => None,
    };
    if let Some(text) = text {
        let (output, truncated) = capped(&text);
        response["output"] = Value::String(output);
        if truncated {
            response["output_truncated"] = Value::Bool(true);
        }
    }
    response
}

fn routing_error(code: &str, message: impl Into<String>) -> Value {
    json!({"kind": "error", "code": code, "message": message.into()})
}

/// What `omo.modelRouting.resolve` reads.
pub struct RoutingInputs<'a> {
    pub cwd: &'a Path,
    pub view: &'a Value,
    /// Config layers that could not be read or parsed.
    pub config_errors: Vec<String>,
    pub discovery: &'a Discovery,
    /// `provider/id` of every model with usable credentials.
    pub available: &'a [String],
    pub parent_model: Option<&'a str>,
    /// The credentialed catalog when the session runs on the priority tier.
    pub fast_catalog: Option<&'a [CatalogModel]>,
}

fn routing_row(
    inputs: &RoutingInputs<'_>,
    kind: &str,
    name: &str,
    agent_name: &str,
    category: Option<&str>,
) -> Value {
    let patterns = exclude_patterns(Some(inputs.view));
    let Some(agent) = inputs.discovery.get(agent_name) else {
        return json!({"kind": kind, "name": name, "error": "agent not found"});
    };
    let mut candidates = listed_candidates(agent, category, Some(inputs.view)).unwrap_or_default();
    if let Some(parent) = inputs.parent_model.filter(|p| !p.trim().is_empty())
        && !candidates.iter().any(|model| model == parent)
    {
        candidates.push(parent.to_owned());
    }
    let (excluded, candidates): (Vec<String>, Vec<String>) = candidates
        .into_iter()
        .partition(|model| excluded_by(&patterns, model).is_some());
    let available: Vec<bool> = candidates
        .iter()
        .map(|model| is_available(inputs.available, model))
        .collect();
    let mut row = json!({
        "kind": kind,
        "name": name,
        "candidates": candidates,
        "available": available,
        "excluded": excluded,
    });
    let choice = choose_model(
        agent,
        &ModelRequest {
            explicit_model: None,
            category,
        },
        &ModelContext {
            view: Some(inputs.view),
            available: inputs.available,
            parent_model: inputs.parent_model,
        },
    );
    match choice {
        Ok(mut choice) => {
            if let Some(catalog) = inputs.fast_catalog {
                inherit_fast_tier(&mut choice, catalog);
            }
            row["source"] = json!(choice.source);
            row["model"] = json!(choice.model);
        }
        Err(error) => {
            row["model"] = Value::Null;
            row["error"] = json!(error);
        }
    }
    row
}

/// `omo.modelRouting.resolve`: how a delegated task of every discovered agent and configured
/// category would pick its model now.
pub fn model_routing(inputs: &RoutingInputs<'_>) -> Value {
    if !inputs.cwd.is_dir() {
        return routing_error(
            "cwd_unavailable",
            format!("{} is not a directory", inputs.cwd.display()),
        );
    }
    if !inputs.config_errors.is_empty() {
        return routing_error("config_invalid", inputs.config_errors.join("; "));
    }
    if inputs.available.is_empty() {
        return routing_error(
            "registry_unavailable",
            "no list of models with usable credentials is available yet",
        );
    }
    let mut rows: Vec<Value> = inputs
        .discovery
        .agents
        .iter()
        .map(|agent| routing_row(inputs, "agent", &agent.name, &agent.name, None))
        .collect();
    for category in category_names(Some(inputs.view)) {
        rows.push(routing_row(
            inputs,
            "category",
            &category,
            DEFAULT_AGENT,
            Some(&category),
        ));
    }
    json!({"schemaVersion": 1, "rows": rows})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::bundled_agents;

    fn record(id: &str, owner: &str, status: &str, started: u64) -> TaskRecord {
        serde_json::from_value(json!({
            "id": id, "agent": "task", "description": "d", "status": status,
            "model": "x/a", "thinking": null, "model_source": "category:quick (fallback)",
            "session_id": "s", "cwd": "/", "background": true, "pid": null,
            "exit_code": null, "error": null, "runs": 1, "started_at_ms": started,
            "finished_at_ms": null, "owner_session": owner
        }))
        .expect("record")
    }

    #[test]
    fn snapshots_omit_absent_fields_and_name_the_category() {
        let snap = snapshot(&record("A", "P", "running", 1));
        assert_eq!(snap["task_id"], "A");
        assert_eq!(snap["category"], "quick");
        assert_eq!(snap["status"], "running");
        assert!(snap.get("pid").is_none());
        assert!(snap.get("name").is_none());
    }

    #[test]
    fn updates_list_active_tasks_first_and_only_the_sessions_own() {
        let records = vec![
            record("Old", "P", "completed", 1),
            record("Live", "P", "running", 2),
            record("Other", "Q", "running", 3),
        ];
        let payload = updated_payload("P", &records);
        let ids: Vec<&str> = payload["tasks"]
            .as_array()
            .expect("tasks")
            .iter()
            .filter_map(|task| task["task_id"].as_str())
            .collect();
        assert_eq!(ids, ["Live", "Old"]);
        assert!(payload.get("truncated_tasks").is_none());
    }

    /// task-integration.md §17.5 test 3: a task start emits once; an identical payload does not.
    #[test]
    fn identical_updates_are_not_repeated() {
        let dir = tempfile::tempdir().expect("tmp");
        let state = StateDir::new(dir.path());
        let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
        let sink = Arc::clone(&seen);
        bind_updates(
            &state.root,
            Arc::new(move |name, payload| {
                assert_eq!(name, TASK_UPDATED);
                sink.lock().expect("seen").push(payload.clone());
            }),
        );
        state.save(&record("Bg", "P", "running", 1)).expect("save");
        assert!(publish_updates(&state, "P"));
        assert!(!publish_updates(&state, "P"));
        let seen = seen.lock().expect("seen");
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0]["tasks"][0]["task_id"], "Bg");
    }

    /// task-integration.md §17.5 tests 1 and 2 (argument and scope errors need no live task).
    #[test]
    fn output_and_send_reject_foreign_ids_and_empty_messages() {
        use crate::manager::TaskManagerOptions;
        use crate::runner::{CancelToken, RunOutcome, RunSpec, TaskRunner};
        struct Never;
        impl TaskRunner for Never {
            fn run<'a>(
                &'a self,
                _spec: &'a RunSpec,
                _cancel: CancelToken,
                _on_start: Box<dyn FnOnce(Option<u32>) + Send + 'a>,
            ) -> crate::runner::BoxFuture<'a, RunOutcome> {
                Box::pin(async { RunOutcome::default() })
            }
        }
        let dir = tempfile::tempdir().expect("tmp");
        let manager = TaskManager::new(TaskManagerOptions {
            state: StateDir::new(dir.path()),
            settings: crate::settings::TaskSettings::default(),
            runner: Arc::new(Never),
            isolation: None,
            observers: Vec::new(),
            hooks: maho_lsp::hooks::HookChain::default(),
            depth: 0,
        });
        let mut foreign = record("Foreign", "Q", "completed", 1);
        foreign.finished_at_ms = Some(2);
        manager.state().save(&foreign).expect("save");
        let output = handle_output(&manager, "P", &json!({"task_id": "Foreign"}));
        assert_eq!(output["kind"], "not_found");
        let caller = Caller {
            session_id: "P".into(),
            root_session: "P".into(),
        };
        let mut own = record("Own", "P", "completed", 1);
        own.finished_at_ms = Some(2);
        manager.state().save(&own).expect("save");
        let empty = handle_send(&manager, &caller, &json!({"to": "Own", "message": ""}));
        assert_eq!(empty["kind"], "invalid_arguments");
        let status = handle_output(&manager, "P", &json!({"task_id": "Own", "mode": "status"}));
        assert_eq!(status["task"]["task_id"], "Own");
        assert!(status.get("output").is_none());
        let bad = handle_output(&manager, "P", &json!({"task_id": "Own", "tail_lines": 0}));
        assert_eq!(bad["kind"], "invalid_arguments");
    }

    /// task-integration.md §17.5 test 7.
    #[test]
    fn model_routing_reports_availability() {
        let dir = tempfile::tempdir().expect("tmp");
        let view = json!({"categories": {"c": {"models": ["x/a", "y/b"]}}});
        let discovery = Discovery {
            agents: bundled_agents(),
            searched: Vec::new(),
        };
        let available = vec!["y/b".to_owned()];
        let inputs = RoutingInputs {
            cwd: dir.path(),
            view: &view,
            config_errors: Vec::new(),
            discovery: &discovery,
            available: &available,
            parent_model: None,
            fast_catalog: None,
        };
        let answer = model_routing(&inputs);
        assert_eq!(answer["schemaVersion"], 1);
        let row = answer["rows"]
            .as_array()
            .expect("rows")
            .iter()
            .find(|row| row["kind"] == "category" && row["name"] == "c")
            .expect("category row")
            .clone();
        assert_eq!(row["available"], json!([false, true]));
        assert_eq!(row["model"], "y/b");
        let missing = model_routing(&RoutingInputs {
            available: &[],
            ..inputs
        });
        assert_eq!(missing["code"], "registry_unavailable");
    }
}
