//! Read-only view of a ulw-loop plan on disk (`.omo/ulw-loop/<session>/`).
//!
//! This reader never writes: it picks the plan the CLI would use from the cached `goals.json` and
//! the newest revision record, without refreshing the materialized views.

use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Directory under the repo root that holds every session's state.
pub const STATE_ROOT: &str = ".omo/ulw-loop";

/// The directory name for a session id, or `None` when nothing usable is left.
pub fn normalize_session_id(raw: &str) -> Option<String> {
    let joined = raw
        .split(['/', '\\'])
        .filter(|segment| !segment.is_empty() && *segment != "." && *segment != "..")
        .collect::<Vec<_>>()
        .join("-");
    let mut mapped = String::with_capacity(joined.len());
    for character in joined.chars() {
        let character = if character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-')
        {
            character
        } else {
            '-'
        };
        if character == '-' && mapped.ends_with('-') {
            continue;
        }
        mapped.push(character);
    }
    let trimmed = mapped
        .trim_start_matches('.')
        .trim_matches(|character| character == '.' || character == '-');
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// `<cwd>/.omo/ulw-loop/<normalized id>`, when the id normalizes to something.
pub fn session_dir(cwd: &Path, session_id: &str) -> Option<PathBuf> {
    normalize_session_id(session_id).map(|id| cwd.join(STATE_ROOT).join(id))
}

#[derive(Clone, Debug, PartialEq)]
pub enum PlanRead {
    Missing,
    Invalid,
    Plan(Value),
}

fn is_plan(value: &Value) -> bool {
    value.get("version").and_then(Value::as_u64) == Some(1)
        && value.get("goals").is_some_and(Value::is_array)
}

fn newest_record(dir: &Path) -> Option<(u64, Value)> {
    let entries = std::fs::read_dir(dir.join("revisions")).ok()?;
    let mut numbered: Vec<(u64, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            let stem = path.file_stem()?.to_str()?.to_owned();
            let is_json = path.extension().and_then(|ext| ext.to_str()) == Some("json");
            if !is_json || stem.len() < 8 || !stem.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            Some((stem.parse().ok()?, path))
        })
        .collect();
    numbered.sort_by(|left, right| right.0.cmp(&left.0));
    numbered.into_iter().find_map(|(number, path)| {
        let record: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
        let plan = record.get("plan")?;
        (record.get("version").and_then(Value::as_u64) == Some(1) && is_plan(plan))
            .then(|| (number, plan.clone()))
    })
}

fn story_ids(plan: &Value) -> HashSet<String> {
    plan["goals"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|story| story.get("id").and_then(Value::as_str))
        .map(str::to_owned)
        .collect()
}

/// The plan of the session directory `dir`, chosen like the CLI does on read.
pub fn read_plan(dir: &Path) -> PlanRead {
    let goals_path = dir.join("goals.json");
    let cached_raw = std::fs::read_to_string(&goals_path).ok();
    let cached = cached_raw
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .filter(is_plan);
    let record = newest_record(dir);
    let chosen = match (cached, record) {
        (None, None) => None,
        (Some(cached), None) => Some(cached),
        (None, Some((_, plan))) => Some(plan),
        (Some(cached), Some((number, plan))) => {
            let record_revision = plan
                .get("revision")
                .and_then(Value::as_u64)
                .unwrap_or(number);
            match cached.get("revision").and_then(Value::as_u64) {
                Some(revision) if revision > record_revision => Some(cached),
                revision
                    if revision.is_none_or(|revision| revision == record_revision)
                        && !story_ids(&cached).is_subset(&story_ids(&plan)) =>
                {
                    let mut restamped = cached;
                    restamped["revision"] = json!(record_revision);
                    Some(restamped)
                }
                _ => Some(plan),
            }
        }
    };
    match chosen {
        Some(plan) => PlanRead::Plan(plan),
        None if cached_raw.is_some() => PlanRead::Invalid,
        None => PlanRead::Missing,
    }
}

fn aggregate_complete(plan: &Value) -> bool {
    plan.pointer("/aggregateCompletion/status")
        .and_then(Value::as_str)
        == Some("complete")
}

fn str_of<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

/// True when the plan still has a story to work on (spec §3 "active incomplete run").
pub fn is_active(plan: &Value) -> bool {
    if aggregate_complete(plan) {
        return false;
    }
    plan["goals"].as_array().into_iter().flatten().any(|story| {
        let steering = str_of(story, "steeringStatus");
        let status = str_of(story, "status");
        let criteria = story["successCriteria"].as_array();
        steering != "superseded"
            && steering != "blocked"
            && matches!(status, "pending" | "in_progress")
            && criteria.is_none_or(|criteria| {
                criteria.is_empty()
                    || criteria
                        .iter()
                        .any(|criterion| str_of(criterion, "status") != "pass")
            })
    })
}

/// True when the run reached aggregate completion.
pub fn is_complete(plan: &Value) -> bool {
    aggregate_complete(plan)
}

/// Story and criterion counts in the CLI's `summary` shape.
pub fn summary(plan: &Value) -> Value {
    let mut stories = Map::new();
    for key in [
        "total",
        "pending",
        "in_progress",
        "complete",
        "failed",
        "blocked",
        "review_blocked",
        "needs_user_decision",
        "superseded",
    ] {
        stories.insert(key.into(), json!(0));
    }
    let mut criteria = [0u64; 5];
    let bump = |map: &mut Map<String, Value>, key: &str| {
        let next = map.get(key).and_then(Value::as_u64).unwrap_or(0) + 1;
        map.insert(key.into(), json!(next));
    };
    for story in plan["goals"].as_array().into_iter().flatten() {
        bump(&mut stories, "total");
        let status = str_of(story, "status");
        if stories.contains_key(status) && status != "total" && status != "superseded" {
            bump(&mut stories, status);
        }
        if str_of(story, "steeringStatus") == "superseded" {
            bump(&mut stories, "superseded");
        }
        for criterion in story["successCriteria"].as_array().into_iter().flatten() {
            criteria[0] += 1;
            match str_of(criterion, "status") {
                "pass" => criteria[1] += 1,
                "fail" => criteria[3] += 1,
                "blocked" => criteria[4] += 1,
                _ => criteria[2] += 1,
            }
        }
    }
    let mut summary = stories;
    summary.insert(
        "criteria".into(),
        json!({"total": criteria[0], "pass": criteria[1], "pending": criteria[2],
            "fail": criteria[3], "blocked": criteria[4]}),
    );
    Value::Object(summary)
}

/// Canonical status text of the plan, used only to notice change between turns.
pub fn status_snapshot(plan: &Value) -> String {
    json!({"ok": true, "plan": plan, "summary": summary(plan)}).to_string()
}
