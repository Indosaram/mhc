//! The three tools of the search group `onboarding` (spec §4.9): parameter checks, the session
//! history listing, and writing chosen candidates to memory.

use maho_ext_api::{AgentToolResult, ContentBlock};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::scan::{Counts, ScanReport, write_digests};
use super::state::iso_time;
use super::understand::CandidateStore;

pub const SEARCH_GROUP: &str = "onboarding";
pub const SESSION_HISTORY_TOOL: &str = "onboarding_session_history";
pub const UNDERSTAND_TOOL: &str = "onboarding_understand";
pub const MEMORY_APPLY_TOOL: &str = "onboarding_memory_apply";

/// Most projects and digests the history tool prints.
const SHOWN: usize = 30;

/// One fact to store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FactRecord {
    pub text: String,
    /// A person's name; `None` files the fact under the project.
    pub about: Option<String>,
    /// `YYYY-MM-DD`.
    pub date: String,
}

/// What writing facts to memory came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApplyOutcome {
    Committed {
        sha: String,
        affected_paths: Vec<String>,
    },
    /// Another terminal outcome, e.g. `no_facts`.
    NotWritten {
        outcome: String,
        affected_paths: Vec<String>,
    },
    /// Memory is off for this session; nothing was written.
    MemoryOff,
}

/// Writes facts to long-term memory in one commit.
pub trait FactApplier: Send + Sync {
    /// # Errors
    /// The write failed; the reason is shown to the model.
    fn apply(
        &self,
        session_id: &str,
        cwd: &Path,
        facts: &[FactRecord],
    ) -> Result<ApplyOutcome, String>;
}

pub fn text_result(text: impl Into<String>, details: Value) -> AgentToolResult {
    AgentToolResult {
        content: vec![ContentBlock::text(text)],
        details,
        structured_content: None,
        usage: None,
        nested_calls: None,
        added_tool_names: None,
        terminate: None,
        is_error: None,
    }
}

pub fn error_result(text: impl Into<String>, details: Value) -> AgentToolResult {
    AgentToolResult {
        is_error: Some(true),
        ..text_result(text, details)
    }
}

fn object<'a>(params: &'a Value, allowed: &[&str]) -> Result<&'a Map<String, Value>, String> {
    let Some(object) = params.as_object() else {
        return Err("Parameters must be an object.".to_owned());
    };
    let unknown: Vec<&str> = object
        .keys()
        .map(String::as_str)
        .filter(|key| !allowed.contains(key))
        .collect();
    if !unknown.is_empty() {
        return Err(format!("Unknown parameter(s): {}.", unknown.join(", ")));
    }
    Ok(object)
}

pub fn session_history_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "workspace_root": {"type": "string", "minLength": 1, "description": "Only projects at or below this directory."},
            "recent_days": {"type": "integer", "minimum": 1, "maximum": 365, "description": "Look back this many days."}
        },
        "additionalProperties": false
    })
}

pub fn understand_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "consent": {"type": "boolean", "description": "true only after the person agreed that session digests go to the model provider."},
            "model": {"type": "string", "minLength": 3, "description": "provider/model; defaults to the session's model."}
        },
        "required": ["consent"],
        "additionalProperties": false
    })
}

pub fn memory_apply_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "understand_id": {"type": "string", "minLength": 1},
            "selected": {"type": "array", "items": {"type": "string", "minLength": 1}}
        },
        "required": ["understand_id", "selected"],
        "additionalProperties": false
    })
}

/// The checked parameters of `onboarding_session_history`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HistoryParams {
    pub workspace_root: Option<PathBuf>,
    pub recent_days: Option<u32>,
}

/// # Errors
/// A parameter is unknown, empty or out of range.
pub fn history_params(params: &Value) -> Result<HistoryParams, String> {
    let object = object(params, &["workspace_root", "recent_days"])?;
    let workspace_root = match object.get("workspace_root") {
        None => None,
        Some(Value::String(root)) if !root.is_empty() => Some(PathBuf::from(root)),
        Some(_) => return Err("workspace_root must be a non-empty path.".to_owned()),
    };
    let recent_days = match object.get("recent_days") {
        None => None,
        Some(Value::Number(number)) => match number.as_u64() {
            Some(days @ 1..=365) => Some(u32::try_from(days).unwrap_or(365)),
            _ => return Err("recent_days must be a whole number from 1 to 365.".to_owned()),
        },
        Some(_) => return Err("recent_days must be a whole number from 1 to 365.".to_owned()),
    };
    Ok(HistoryParams {
        workspace_root,
        recent_days,
    })
}

fn counts_line(name: &str, counts: &Result<Counts, String>) -> String {
    match counts {
        Ok(counts) => format!(
            "{name}: found {}, read {}, cap {}",
            counts.found,
            counts.read,
            counts
                .cap
                .map_or_else(|| "none".to_owned(), |cap| cap.to_string())
        ),
        Err(reason) => format!("{name}: failed ({reason})"),
    }
}

fn counts_json(counts: &Result<Counts, String>) -> Value {
    match counts {
        Ok(counts) => counts.to_json(),
        Err(reason) => json!({"error": reason}),
    }
}

/// Writes the digests file and renders the tool result of a finished scan.
pub fn session_history_result(state_dir: &Path, report: &ScanReport) -> AgentToolResult {
    let file = match write_digests(state_dir, report) {
        Ok(file) => file,
        Err(error) => {
            return error_result(
                format!(
                    "Scan {} could not save its digests: {error}",
                    report.scan_id
                ),
                Value::Null,
            );
        }
    };
    let mut out = vec![
        format!("scan {}", report.scan_id),
        counts_line("projects", &report.projects),
        counts_line("sessions", &report.sessions),
    ];
    if report.project_list.is_empty() {
        out.push("No projects found.".to_owned());
    } else {
        out.push("Projects (newest first):".to_owned());
        for project in report.project_list.iter().take(SHOWN) {
            let sources: Vec<&str> = project.sources.iter().map(String::as_str).collect();
            out.push(format!(
                "- {} ({}) {} thread(s), last active {}",
                project.path.display(),
                sources.join(", "),
                project.threads,
                iso_time(project.last_active)
            ));
        }
        if report.project_list.len() > SHOWN {
            out.push(format!("{} more", report.project_list.len() - SHOWN));
        }
    }
    out.push(format!(
        "Digests ({}) in {}:",
        report.digests.len(),
        file.display()
    ));
    out.extend(
        report
            .digests
            .iter()
            .take(SHOWN)
            .map(super::scan::Digest::to_json_line),
    );
    let more = report.digests.len().saturating_sub(SHOWN);
    out.push(format!("{more} more in the file."));
    text_result(
        out.join("\n"),
        json!({
            "scanId": report.scan_id,
            "digestsFile": file.to_string_lossy(),
            "sources": {
                "projects": counts_json(&report.projects),
                "sessions": counts_json(&report.sessions),
            },
            "projectCount": report.project_list.len(),
            "digestCount": report.digests.len(),
        }),
    )
}

/// The checked parameters of `onboarding_understand`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnderstandParams {
    pub model: Option<String>,
}

/// Consent is checked before anything else.
///
/// # Errors
/// No consent, or a malformed parameter; the text is the tool's error.
pub fn understand_params(params: &Value) -> Result<UnderstandParams, String> {
    if params.get("consent") != Some(&Value::Bool(true)) {
        return Err(
            "Ask the person first: understanding sends their session digests to the \
                    model provider. Call again with consent: true only after they agree."
                .to_owned(),
        );
    }
    let object = object(params, &["consent", "model"])?;
    let model = match object.get("model") {
        None => None,
        Some(Value::String(model)) if model.chars().count() >= 3 => Some(model.clone()),
        Some(_) => return Err("model must be provider/model.".to_owned()),
    };
    Ok(UnderstandParams { model })
}

/// `onboarding_memory_apply`.
pub fn memory_apply(
    params: &Value,
    store: &CandidateStore,
    applier: Option<&dyn FactApplier>,
    session_id: &str,
    cwd: &Path,
) -> AgentToolResult {
    let checked = object(params, &["understand_id", "selected"]).and_then(|object| {
        let id = object
            .get("understand_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| "understand_id must be a non-empty string.".to_owned())?;
        let selected = object
            .get("selected")
            .and_then(Value::as_array)
            .ok_or_else(|| "selected must be a list of candidate ids.".to_owned())?
            .iter()
            .map(|item| {
                item.as_str()
                    .filter(|item| !item.is_empty())
                    .map(str::to_owned)
                    .ok_or_else(|| "selected must hold non-empty candidate ids.".to_owned())
            })
            .collect::<Result<Vec<String>, String>>()?;
        Ok((id.to_owned(), selected))
    });
    let (id, selected) = match checked {
        Ok(checked) => checked,
        Err(reason) => return error_result(reason, Value::Null),
    };
    let Some(candidates) = store.get(&id) else {
        return error_result(
            format!("There is no open understanding {id}; run onboarding_understand again."),
            Value::Null,
        );
    };
    let unknown: Vec<&str> = selected
        .iter()
        .map(String::as_str)
        .filter(|chosen| !candidates.iter().any(|candidate| candidate.id == *chosen))
        .collect();
    if !unknown.is_empty() {
        return error_result(
            format!(
                "Not candidates of {id}: {}. Nothing was written.",
                unknown.join(", ")
            ),
            Value::Null,
        );
    }
    if selected.is_empty() {
        return text_result(
            "Nothing was selected, so nothing was written.",
            json!({"outcome": "no_facts", "affectedPaths": []}),
        );
    }
    let off = "Memory is off in this session, so nothing was written.";
    let Some(applier) = applier else {
        return error_result(off, Value::Null);
    };
    let date = iso_time(SystemTime::now())
        .get(..10)
        .unwrap_or_default()
        .to_owned();
    let facts: Vec<FactRecord> = candidates
        .iter()
        .filter(|candidate| selected.contains(&candidate.id))
        .map(|candidate| FactRecord {
            text: candidate.text.clone(),
            about: candidate.about.clone(),
            date: date.clone(),
        })
        .collect();
    match applier.apply(session_id, cwd, &facts) {
        Ok(ApplyOutcome::Committed {
            sha,
            affected_paths,
        }) => {
            store.close(&id);
            let short: String = sha.chars().take(10).collect();
            text_result(
                format!(
                    "Saved {} fact(s) in memory commit {short}: {}.",
                    facts.len(),
                    affected_paths.join(", ")
                ),
                json!({"outcome": "committed", "sha": sha, "affectedPaths": affected_paths}),
            )
        }
        Ok(ApplyOutcome::NotWritten {
            outcome,
            affected_paths,
        }) => text_result(
            format!("Not written ({outcome})."),
            json!({"outcome": outcome, "affectedPaths": affected_paths}),
        ),
        Ok(ApplyOutcome::MemoryOff) => error_result(off, Value::Null),
        Err(reason) => error_result(
            format!("Not written: {reason}"),
            json!({"kind": "unavailable", "reason": reason}),
        ),
    }
}
