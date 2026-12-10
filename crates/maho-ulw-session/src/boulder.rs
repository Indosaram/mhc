//! Read-only view of `.omo/boulder.json`, the work state the `ulw-execute` skill keeps.

use crate::checklist::{Checklist, parse_checklist};
use serde_json::Value;
use std::path::{Path, PathBuf};

pub const BOULDER_PATH: &str = ".omo/boulder.json";
const SESSION_PREFIXES: [&str; 3] = ["codex:", "opencode:", "senpi:"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Work {
    pub work_id: String,
    pub plan_name: String,
    pub active_plan: String,
    pub status: Option<String>,
    pub session_ids: Vec<String>,
    pub worktree_path: Option<String>,
    pub started_at: Option<String>,
    pub updated_at: Option<String>,
}

/// What the boulder file says about one session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BoulderRead {
    /// The file is missing, unreadable or not a usable work state.
    NoState,
    /// The file is usable but names no work for this session.
    NoWork,
    Work(Work),
}

/// The key a session is listed under in `session_ids`.
pub fn session_key(session_id: &str) -> String {
    format!("senpi:{session_id}")
}

fn normalize_session(id: &str) -> String {
    if SESSION_PREFIXES.iter().any(|prefix| id.starts_with(prefix)) {
        id.to_owned()
    } else {
        format!("opencode:{id}")
    }
}

fn string_of(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn sessions_of(value: &Value) -> Vec<String> {
    value
        .get("session_ids")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(normalize_session)
        .collect()
}

fn work_of(id: &str, value: &Value) -> Work {
    Work {
        work_id: string_of(value, "work_id").unwrap_or_else(|| id.to_owned()),
        plan_name: string_of(value, "plan_name").unwrap_or_default(),
        active_plan: string_of(value, "active_plan").unwrap_or_default(),
        status: string_of(value, "status"),
        session_ids: sessions_of(value),
        worktree_path: string_of(value, "worktree_path"),
        started_at: string_of(value, "started_at"),
        updated_at: string_of(value, "updated_at"),
    }
}

fn legacy_root_work(root: &Value) -> Option<Work> {
    let truthy = |key: &str| string_of(root, key).is_some();
    if !(truthy("active_plan") && truthy("plan_name") && truthy("started_at")) {
        return None;
    }
    let plan_name = string_of(root, "plan_name").unwrap_or_default();
    let mut work = work_of("", root);
    work.work_id = format!("{plan_name}-legacy");
    Some(work)
}

fn timestamp_ms(text: Option<&str>) -> i64 {
    text.and_then(parse_utc_millis).unwrap_or(0)
}

/// Milliseconds since the epoch for an RFC 3339 UTC time (`YYYY-MM-DDTHH:MM:SS[.fff]Z`).
fn parse_utc_millis(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    if bytes.len() < 20 || bytes[4] != b'-' || bytes[7] != b'-' || bytes[10] != b'T' {
        return None;
    }
    let number = |range: std::ops::Range<usize>| text.get(range)?.parse::<i64>().ok();
    let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
    let (hour, minute, second) = (number(11..13)?, number(14..16)?, number(17..19)?);
    let millis = match text.get(19..20) {
        Some(".") => {
            let digits: String = text[20..]
                .chars()
                .take_while(char::is_ascii_digit)
                .take(3)
                .collect();
            format!("{digits:0<3}").parse::<i64>().ok()?
        }
        _ => 0,
    };
    let (y, m) = if month <= 2 {
        (year - 1, month + 9)
    } else {
        (year, month - 3)
    };
    let era = y.div_euclid(400);
    let year_of_era = y - era * 400;
    let day_of_year = (153 * m + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    Some(((days * 24 + hour) * 60 + minute) * 60_000 + second * 1000 + millis)
}

/// The work `session_id` belongs to in the boulder file under `cwd`.
pub fn read_work(cwd: &Path, session_id: &str) -> BoulderRead {
    let Ok(raw) = std::fs::read_to_string(cwd.join(BOULDER_PATH)) else {
        return BoulderRead::NoState;
    };
    let Ok(root) = serde_json::from_str::<Value>(&raw) else {
        return BoulderRead::NoState;
    };
    let Some(object) = root.as_object() else {
        return BoulderRead::NoState;
    };
    if object.is_empty() {
        return BoulderRead::NoState;
    }
    let works: Vec<Work> = match root.get("works") {
        Some(Value::Object(map)) => {
            if map.values().any(|value| !value.is_object()) {
                return BoulderRead::NoState;
            }
            map.iter().map(|(id, value)| work_of(id, value)).collect()
        }
        Some(Value::Array(items)) => {
            if items.iter().any(|value| !value.is_object()) {
                return BoulderRead::NoState;
            }
            items.iter().map(|value| work_of("", value)).collect()
        }
        Some(_) => return BoulderRead::NoState,
        None => match legacy_root_work(&root) {
            Some(work) => vec![work],
            None => return BoulderRead::NoState,
        },
    };
    let key = session_key(session_id);
    let mut best: Option<&Work> = None;
    for work in works.iter().filter(|work| work.session_ids.contains(&key)) {
        let stamp = |work: &Work| {
            timestamp_ms(work.updated_at.as_deref().or(work.started_at.as_deref()))
        };
        if best.is_none_or(|current| stamp(work) > stamp(current)) {
            best = Some(work);
        }
    }
    if let Some(work) = best {
        return BoulderRead::Work(work.clone());
    }
    if root.get("works").is_some()
        && sessions_of(&root).contains(&key)
        && let Some(work) = legacy_root_work(&root)
    {
        return BoulderRead::Work(work);
    }
    BoulderRead::NoWork
}

/// The plan file of `work`: under the worktree when it has its own copy there.
pub fn plan_path(cwd: &Path, work: &Work) -> PathBuf {
    let plan = cwd.join(&work.active_plan);
    if let Some(worktree) = work.worktree_path.as_deref()
        && let Ok(relative) = plan.strip_prefix(cwd)
    {
        let candidate = Path::new(worktree).join(relative);
        if candidate.is_file() {
            return candidate;
        }
    }
    plan
}

/// The checklist of `work`'s plan; an unreadable plan counts as empty.
pub fn work_checklist(cwd: &Path, work: &Work) -> Checklist {
    std::fs::read_to_string(plan_path(cwd, work))
        .map(|text| parse_checklist(&text))
        .unwrap_or_default()
}

/// True when the work can be continued: active or paused, and its plan has rows.
pub fn is_continuable(work: &Work, checklist: &Checklist) -> bool {
    matches!(work.status.as_deref(), Some("active" | "paused")) && checklist.total > 0
}
