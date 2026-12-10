//! `omo.dag.*` RPC methods for external clients (task-integration.md §17.3): run list, run
//! snapshot, journal history and a journal subscription whose appends arrive as `omo.dag.event`.
//! Method, event, field and error names and the numeric bounds are interface facts.
use crate::scheduler::{RunEvent, WorkflowScheduler};
use crate::state::{RunStatus, WorkflowRun};
use crate::store::WorkflowStore;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub const DAG_LIST: &str = "omo.dag.list";
pub const DAG_SNAPSHOT: &str = "omo.dag.snapshot";
pub const DAG_HISTORY: &str = "omo.dag.history";
pub const DAG_SUBSCRIBE: &str = "omo.dag.subscribe";
pub const DAG_EVENT: &str = "omo.dag.event";

pub const DEFAULT_LIST_LIMIT: u64 = 100;
pub const MAX_LIST_LIMIT: u64 = 256;
pub const DEFAULT_HISTORY_LIMIT: u64 = 256;
pub const MAX_HISTORY_LIMIT: u64 = 1_000;

/// Emits one RPC event (`name`, payload).
pub type Emitter = Arc<dyn Fn(&str, &Value) + Send + Sync>;

fn ok(value: Value) -> Value {
    json!({"ok": true, "value": value})
}

/// The `omo.dag.*` error shape.
pub fn error(code: &str, message: impl Into<String>) -> Value {
    json!({"ok": false, "error": {"code": code, "message": message.into()}})
}

fn invalid(message: impl Into<String>) -> Value {
    error("invalid_arguments", message)
}

fn status_of(name: &str) -> Option<RunStatus> {
    [
        RunStatus::Pending,
        RunStatus::Running,
        RunStatus::Paused,
        RunStatus::Completed,
        RunStatus::Failed,
        RunStatus::Cancelled,
    ]
    .into_iter()
    .find(|status| status.as_str() == name)
}

/// An optional integer field within `range`; `Err` carries the error response.
fn bounded(
    data: &Value,
    key: &str,
    default: Option<u64>,
    range: std::ops::RangeInclusive<u64>,
) -> Result<Option<u64>, Value> {
    match data.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => value
            .as_u64()
            .filter(|n| range.contains(n))
            .map(Some)
            .ok_or_else(|| {
                invalid(format!(
                    "`{key}` must be an integer from {} to {}",
                    range.start(),
                    range.end()
                ))
            }),
    }
}

fn list_entry(run: &WorkflowRun) -> Value {
    json!({
        "runId": run.run_id,
        "name": run.name,
        "parentSessionId": run.parent_session,
        "status": run.status.as_str(),
        "createdAt": run.created_at,
        "updatedAt": run.updated_at,
        "counts": run.state_counts(),
    })
}

/// `omo.dag.list`: `{limit?, statuses?}` → the session's runs, newest first.
pub fn list(scheduler: &WorkflowScheduler, session: &str, data: &Value) -> Value {
    let limit = match bounded(data, "limit", Some(DEFAULT_LIST_LIMIT), 1..=MAX_LIST_LIMIT) {
        Ok(limit) => limit.unwrap_or(DEFAULT_LIST_LIMIT),
        Err(response) => return response,
    };
    let statuses = match data.get("statuses") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => {
            let mut statuses = Vec::new();
            for item in items {
                match item.as_str().and_then(status_of) {
                    Some(status) => statuses.push(status),
                    None => return invalid(format!("unknown run status {item}")),
                }
            }
            Some(statuses)
        }
        Some(_) => return invalid("`statuses` must be an array of run statuses"),
    };
    let runs: Vec<Value> = scheduler
        .list(session)
        .iter()
        .filter(|run| {
            statuses
                .as_ref()
                .is_none_or(|wanted| wanted.contains(&run.status))
        })
        .take(usize::try_from(limit).unwrap_or(usize::MAX))
        .map(list_entry)
        .collect();
    ok(json!({"runs": runs, "limit": limit}))
}

/// The session's run `runId`, or the error response.
fn owned_run(
    scheduler: &WorkflowScheduler,
    session: &str,
    data: &Value,
) -> Result<WorkflowRun, Value> {
    let Some(run_id) = data
        .get("runId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
    else {
        return Err(invalid("`runId` is required"));
    };
    let run = scheduler
        .list(session)
        .into_iter()
        .find(|run| run.run_id == run_id)
        .or_else(|| scheduler.store().load(run_id))
        .ok_or_else(|| error("run_not_found", format!("no workflow run {run_id}")))?;
    if run.parent_session != session {
        return Err(error(
            "run_not_owned",
            format!("workflow run {run_id} belongs to another session"),
        ));
    }
    Ok(run)
}

fn run_value(run: &WorkflowRun) -> Value {
    let nodes: Vec<Value> = run
        .nodes
        .values()
        .map(|node| {
            json!({
                "id": node.id,
                "state": node.state.as_str(),
                "taskId": node.task_id,
                "attempts": node.attempt,
                "error": node.error.as_ref().map(|error| json!({"code": error.code, "message": error.message})),
            })
        })
        .collect();
    json!({
        "runId": run.run_id,
        "name": run.name,
        "status": run.status.as_str(),
        "nodes": nodes,
        "createdAt": run.created_at,
        "updatedAt": run.updated_at,
        "finishedAt": run.finished_at,
    })
}

/// `omo.dag.snapshot`: `{runId}` → the run with its nodes.
pub fn snapshot(scheduler: &WorkflowScheduler, session: &str, data: &Value) -> Value {
    match owned_run(scheduler, session, data) {
        Ok(run) => ok(run_value(&run)),
        Err(response) => response,
    }
}

/// Every journal event of `run_id`, numbered from 1 in file order; `Err` when the journal cannot
/// be read or a line cannot be parsed.
fn journal(store: &WorkflowStore, run_id: &str) -> Result<Vec<Value>, String> {
    let text = match std::fs::read_to_string(store.journal_path(run_id)) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.to_string()),
    };
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .enumerate()
        .map(|(index, line)| {
            serde_json::from_str::<Value>(line)
                .map_err(|error| format!("journal line {} is unreadable: {error}", index + 1))
        })
        .collect()
}

fn event_value(run_id: &str, seq: usize, event: &Value) -> Value {
    json!({
        "runId": run_id,
        "seq": seq,
        "type": event.get("event").cloned().unwrap_or(Value::Null),
        "data": event,
    })
}

/// The history page of `run` for `data` (`sinceSeq`, `limit`, `throughSeq`).
fn history_page(
    scheduler: &WorkflowScheduler,
    run: &WorkflowRun,
    data: &Value,
) -> Result<Value, Value> {
    let since = bounded(data, "sinceSeq", Some(0), 0..=u64::MAX)?.unwrap_or(0);
    let limit = bounded(
        data,
        "limit",
        Some(DEFAULT_HISTORY_LIMIT),
        1..=MAX_HISTORY_LIMIT,
    )?
    .unwrap_or(DEFAULT_HISTORY_LIMIT);
    let through = bounded(data, "throughSeq", None, 0..=u64::MAX)?;
    let events = journal(scheduler.store(), &run.run_id)
        .map_err(|message| error("history_unavailable", message))?;
    let high = events.len();
    let through = through.map_or(high, |n| usize::try_from(n).unwrap_or(usize::MAX).min(high));
    let since = usize::try_from(since).unwrap_or(usize::MAX);
    let page: Vec<Value> = events
        .iter()
        .enumerate()
        .map(|(index, event)| (index + 1, event))
        .filter(|(seq, _)| *seq > since && *seq <= through)
        .take(usize::try_from(limit).unwrap_or(usize::MAX))
        .map(|(seq, event)| event_value(&run.run_id, seq, event))
        .collect();
    let next = page
        .last()
        .and_then(|event| event["seq"].as_u64())
        .map_or(since, |seq| usize::try_from(seq).unwrap_or(since));
    Ok(json!({"events": page, "nextSeq": next, "highWaterSeq": high}))
}

/// `omo.dag.history`: `{runId, sinceSeq?, limit?, throughSeq?}` → `{events, nextSeq, highWaterSeq}`.
pub fn history(scheduler: &WorkflowScheduler, session: &str, data: &Value) -> Value {
    let page =
        owned_run(scheduler, session, data).and_then(|run| history_page(scheduler, &run, data));
    match page {
        Ok(page) => ok(page),
        Err(response) => response,
    }
}

/// Journal positions already sent per run, and the sessions whose appends are forwarded.
#[derive(Default)]
struct Forwarding {
    sent: HashMap<String, usize>,
    sessions: HashSet<(PathBuf, String)>,
}

static FORWARDING: Mutex<Option<Forwarding>> = Mutex::new(None);

fn with_forwarding<T>(change: impl FnOnce(&mut Forwarding) -> T) -> T {
    change(
        FORWARDING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_or_insert_with(Forwarding::default),
    )
}

fn run_of(event: &RunEvent) -> &str {
    match event {
        RunEvent::NodeStarted { run_id, .. }
        | RunEvent::NodeRetryScheduled { run_id, .. }
        | RunEvent::NodeSettled { run_id, .. }
        | RunEvent::RunSettled { run_id, .. } => run_id,
    }
}

/// Emits every journal line of `run_id` past the last one sent; returns how many were sent.
pub fn forward_appends(scheduler: &WorkflowScheduler, run_id: &str, emit: &Emitter) -> usize {
    let Ok(events) = journal(scheduler.store(), run_id) else {
        return 0;
    };
    let from = with_forwarding(|forwarding| {
        let sent = forwarding.sent.entry(run_id.to_owned()).or_insert(0);
        let from = *sent;
        *sent = events.len().max(from);
        from
    });
    for (index, event) in events.iter().enumerate().skip(from) {
        emit(DAG_EVENT, &event_value(run_id, index + 1, event));
    }
    events.len().saturating_sub(from)
}

/// `omo.dag.subscribe`: the history answer plus the run snapshot; afterwards every journal append
/// of the session's runs is emitted as [`DAG_EVENT`].
pub fn subscribe(
    scheduler: &Arc<WorkflowScheduler>,
    session: &str,
    data: &Value,
    emit: Emitter,
) -> Value {
    let run = match owned_run(scheduler, session, data) {
        Ok(run) => run,
        Err(response) => return response,
    };
    let page = match history_page(scheduler, &run, data) {
        Ok(page) => page,
        Err(response) => return response,
    };
    let high = page["highWaterSeq"].as_u64().unwrap_or(0);
    with_forwarding(|forwarding| {
        let sent = forwarding.sent.entry(run.run_id.clone()).or_insert(0);
        *sent = (*sent).max(usize::try_from(high).unwrap_or(usize::MAX));
    });
    let key = (scheduler.store().root.clone(), session.to_owned());
    let first = with_forwarding(|forwarding| forwarding.sessions.insert(key));
    if first && let Ok(runtime) = tokio::runtime::Handle::try_current() {
        let mut events = scheduler.subscribe();
        let scheduler = Arc::clone(scheduler);
        let session = session.to_owned();
        drop(runtime.spawn(async move {
            loop {
                match events.recv().await {
                    Ok(event) => {
                        let run_id = run_of(&event).to_owned();
                        let owned = scheduler
                            .store()
                            .load(&run_id)
                            .is_some_and(|run| run.parent_session == session);
                        if owned {
                            forward_appends(&scheduler, &run_id, &emit);
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                }
            }
        }));
    }
    ok(json!({
        "schemaVersion": 1,
        "eventName": DAG_EVENT,
        "snapshot": run_value(&run),
        "highWaterSeq": high,
        "page": page,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::event;

    #[test]
    fn statuses_parse_and_bounds_hold() {
        assert_eq!(status_of("paused"), Some(RunStatus::Paused));
        assert_eq!(status_of("bogus"), None);
        assert!(bounded(&json!({"limit": 0}), "limit", Some(1), 1..=256).is_err());
        assert_eq!(
            bounded(&json!({}), "limit", Some(100), 1..=256).expect("default"),
            Some(100)
        );
    }

    #[test]
    fn journal_lines_are_numbered_and_corruption_is_reported() {
        let dir = tempfile::tempdir().expect("tmp");
        let store = WorkflowStore::in_state_dir(dir.path());
        assert_eq!(
            journal(&store, "r1").expect("missing journal"),
            Vec::<Value>::new()
        );
        store
            .append("r1", &event("run_started", None, Value::Null))
            .expect("append");
        store
            .append("r1", &event("node_started", Some("a"), Value::Null))
            .expect("append");
        let events = journal(&store, "r1").expect("journal");
        assert_eq!(events.len(), 2);
        let second = event_value("r1", 2, &events[1]);
        assert_eq!(second["seq"], 2);
        assert_eq!(second["type"], "node_started");
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(store.journal_path("r1"))
            .expect("open");
        std::io::Write::write_all(&mut file, b"{broken\n").expect("write");
        assert!(journal(&store, "r1").is_err());
    }
}
