//! The desktop RPCs `omo.onboarding.scan`, `.apply`, `.understand` (with `.skip` / `.stop`),
//! `.projects` and `.sessions` (spec §4.11). Method names, event names and wire keys are
//! interface facts; events go out on the extension RPC event channel.

use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use super::extension::Shared;
use super::scan::{
    Project, ScanOptions, ScanReport, Source, clip, digest, list_transcripts, read_meta, scan,
    write_digests,
};
use super::understand::{Progress, RunControl, understand};

pub const SCAN_RPC: &str = "omo.onboarding.scan";
pub const SCAN_EVENT: &str = "omo.onboarding.scan.event";
pub const APPLY_RPC: &str = "omo.onboarding.apply";
pub const UNDERSTAND_RPC: &str = "omo.onboarding.understand";
pub const UNDERSTAND_EVENT: &str = "omo.onboarding.understand.event";
pub const UNDERSTAND_SKIP_RPC: &str = "omo.onboarding.understand.skip";
pub const UNDERSTAND_STOP_RPC: &str = "omo.onboarding.understand.stop";
pub const PROJECTS_RPC: &str = "omo.onboarding.projects";
pub const SESSIONS_RPC: &str = "omo.onboarding.sessions";
pub const SESSIONS_EVENT: &str = "omo.onboarding.sessions.event";

/// Emits one event on the extension RPC event channel.
pub type Emitter = Arc<dyn Fn(&str, Value) + Send + Sync>;

/// Stages `omo.onboarding.apply` accepts.
pub const APPLY_STAGES: [&str; 4] = ["credentials", "assets", "providers", "model-choices"];

/// Why the import lanes report nothing: this build brings settings over with `mhc import-omo`.
pub const IMPORT_ELSEWHERE: &str =
    "Bringing settings over from another agent is done with `mhc import-omo`, not by this scan.";

fn unavailable(reason: impl Into<String>) -> Value {
    json!({"kind": "unavailable", "reason": reason.into()})
}

fn invalid(reason: impl Into<String>) -> Value {
    json!({"kind": "invalid", "reason": reason.into()})
}

fn request_object(input: &Value) -> Result<Map<String, Value>, String> {
    match input {
        Value::Null => Ok(Map::new()),
        Value::Object(object) => Ok(object.clone()),
        _ => Err("The request must be an object.".to_owned()),
    }
}

fn string_list(object: &Map<String, Value>, key: &str) -> Result<Vec<String>, String> {
    match object.get(key) {
        None => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| format!("{key} must be a list of strings."))
            })
            .collect(),
        Some(_) => Err(format!("{key} must be a list of strings.")),
    }
}

fn homes(object: &Map<String, Value>) -> Result<Vec<(Source, PathBuf)>, String> {
    let Some(Value::Array(items)) = object.get("homes") else {
        return Err("homes must be a list of {source, homePath}.".to_owned());
    };
    items
        .iter()
        .map(|item| {
            let source = item
                .get("source")
                .and_then(Value::as_str)
                .and_then(Source::parse);
            let home = item.get("homePath").and_then(Value::as_str);
            match (source, home) {
                (Some(source), Some(home)) if !home.is_empty() => Ok((source, PathBuf::from(home))),
                _ => Err("each home needs source claudeAgent|codex and a homePath.".to_owned()),
            }
        })
        .collect()
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn scan_event(
    emit: &Emitter,
    scan_id: &str,
    started: Instant,
    kind: &str,
    source: &str,
    extra: Value,
) {
    let mut event = json!({
        "scanId": scan_id,
        "kind": kind,
        "source": source,
        "elapsedMs": elapsed_ms(started),
    });
    if let (Some(event), Value::Object(extra)) = (event.as_object_mut(), extra) {
        event.extend(extra);
    }
    emit(SCAN_EVENT, event);
}

/// `omo.onboarding.scan`: answers `{scanId}` and streams the scan as events.
pub fn start_scan(shared: &Arc<Shared>, input: &Value, emit: Emitter) -> Value {
    let object = match request_object(input) {
        Ok(object) => object,
        Err(reason) => return unavailable(reason),
    };
    if object
        .get("includeCustomProviders")
        .is_some_and(|value| !value.is_boolean())
    {
        return unavailable("includeCustomProviders must be a boolean.");
    }
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return unavailable("No async runtime is running.");
    };
    let scan_id = format!("desktop-{}", uuid::Uuid::new_v4());
    let shared = Arc::clone(shared);
    let id = scan_id.clone();
    runtime.spawn(async move { run_scan(&shared, &id, &emit).await });
    json!({"scanId": scan_id})
}

async fn run_scan(shared: &Arc<Shared>, scan_id: &str, emit: &Emitter) {
    let started = Instant::now();
    let options = shared.tour.config.scan.clone();
    scan_event(
        emit,
        scan_id,
        started,
        "source_started",
        "detect",
        json!({}),
    );
    let mut present = 0usize;
    for (source, home) in &options.homes {
        let found = home.is_dir();
        present += usize::from(found);
        scan_event(
            emit,
            scan_id,
            started,
            "item",
            "detect",
            json!({"item": {
                "id": source.as_str(),
                "kind": "home",
                "state": if found { "found" } else { "missing" },
                "detail": home.to_string_lossy(),
            }}),
        );
    }
    scan_event(
        emit,
        scan_id,
        started,
        "source_done",
        "detect",
        json!({"counts": {"found": present, "read": present, "cap": null}}),
    );
    for source in ["providers", "credentials", "assets", "model-choices"] {
        scan_event(
            emit,
            scan_id,
            started,
            "source_failed",
            source,
            json!({"reason": IMPORT_ELSEWHERE}),
        );
    }
    scan_event(
        emit,
        scan_id,
        started,
        "source_started",
        "projects",
        json!({}),
    );
    scan_event(
        emit,
        scan_id,
        started,
        "source_started",
        "sessions",
        json!({}),
    );
    let id = scan_id.to_owned();
    let report = match tokio::task::spawn_blocking(move || scan(&id, &options)).await {
        Ok(report) => report,
        Err(error) => {
            for source in ["projects", "sessions"] {
                scan_event(
                    emit,
                    scan_id,
                    started,
                    "source_failed",
                    source,
                    json!({"reason": error.to_string()}),
                );
            }
            scan_event(emit, scan_id, started, "done", "all", json!({}));
            return;
        }
    };
    report_projects(emit, scan_id, started, &report);
    report_sessions(emit, scan_id, started, &report);
    if let Err(error) = write_digests(shared.tour.config.state.dir(), &report) {
        maho_ext_api::diagnostic(&format!("onboarding scan {scan_id}: {error}"));
    }
    shared.remember_scan(report);
    scan_event(emit, scan_id, started, "done", "all", json!({}));
}

fn report_projects(emit: &Emitter, scan_id: &str, started: Instant, report: &ScanReport) {
    match &report.projects {
        Ok(counts) => {
            for project in &report.project_list {
                let path = project.path.to_string_lossy();
                scan_event(
                    emit,
                    scan_id,
                    started,
                    "item",
                    "projects",
                    json!({"item": {
                        "id": path,
                        "kind": "project",
                        "state": "found",
                        "detail": format!("{} thread(s)", project.threads),
                        "project": path,
                    }}),
                );
            }
            scan_event(
                emit,
                scan_id,
                started,
                "source_done",
                "projects",
                json!({"counts": counts.to_json()}),
            );
        }
        Err(reason) => scan_event(
            emit,
            scan_id,
            started,
            "source_failed",
            "projects",
            json!({"reason": reason}),
        ),
    }
}

fn report_sessions(emit: &Emitter, scan_id: &str, started: Instant, report: &ScanReport) {
    match &report.sessions {
        Ok(counts) => {
            for digest in &report.digests {
                let mut item = json!({
                    "id": digest.key,
                    "kind": "session",
                    "state": "read",
                    "project": digest.cwd,
                });
                if let Some(request) = &digest.first_request {
                    item["detail"] = json!(clip(request, 140));
                }
                scan_event(
                    emit,
                    scan_id,
                    started,
                    "item",
                    "sessions",
                    json!({ "item": item }),
                );
            }
            scan_event(
                emit,
                scan_id,
                started,
                "source_done",
                "sessions",
                json!({"counts": counts.to_json()}),
            );
        }
        Err(reason) => scan_event(
            emit,
            scan_id,
            started,
            "source_failed",
            "sessions",
            json!({"reason": reason}),
        ),
    }
}

/// `omo.onboarding.apply`. Every stage imports from another agent's setup, which this build
/// leaves to `mhc import-omo`; a well-formed request with stages is therefore unavailable.
pub fn apply(shared: &Shared, input: &Value) -> Value {
    let Some(object) = input.as_object() else {
        return invalid("The request must be an object.");
    };
    let Some(scan_id) = object.get("scanId").and_then(Value::as_str) else {
        return invalid("scanId is required.");
    };
    if shared.scan_report(scan_id).is_none() {
        return invalid(format!("Unknown scan {scan_id}."));
    }
    let Some(Value::Array(stages)) = object.get("stages") else {
        return invalid("stages must be a list.");
    };
    let mut chosen = Vec::new();
    for stage in stages {
        match stage.as_str() {
            Some(stage) if APPLY_STAGES.contains(&stage) => chosen.push(stage),
            _ => {
                return invalid(format!("stages may only hold {}.", APPLY_STAGES.join(", ")));
            }
        }
    }
    if chosen.is_empty() {
        return json!({"scanId": scan_id, "applied": []});
    }
    unavailable(IMPORT_ELSEWHERE)
}

fn understand_event(emit: &Emitter, base: &Value, bytes: usize, started: Instant, extra: Value) {
    let mut event = base.clone();
    if let Some(object) = event.as_object_mut() {
        object.insert("bytesRead".to_owned(), json!(bytes));
        object.insert("toolCalls".to_owned(), json!(0));
        object.insert("elapsedMs".to_owned(), json!(elapsed_ms(started)));
        if let Value::Object(extra) = extra {
            object.extend(extra);
        }
    }
    emit(UNDERSTAND_EVENT, event);
}

fn progress_event(progress: &Progress) -> Value {
    match progress {
        Progress::StepStarted(step) => json!({"kind": "step_started", "step": step.to_json()}),
        Progress::StepDone(step) => json!({"kind": "step_done", "step": step.to_json()}),
        Progress::StepSkipped(step) => {
            json!({"kind": "step_done", "step": step.to_json(), "skipped": true})
        }
        Progress::StepFailed {
            step,
            reason,
            retrying,
        } => json!({
            "kind": "step_failed",
            "step": step.to_json(),
            "reason": reason,
            "retrying": retrying,
        }),
        Progress::Fact(candidate) => json!({"kind": "fact", "fact": candidate.to_json()}),
        Progress::Budget(budget) => json!({"kind": "budget", "budget": budget}),
    }
}

/// `omo.onboarding.understand`: answers `{understandId}` and streams the run as events.
pub fn start_understand(shared: &Arc<Shared>, input: &Value, emit: Emitter) -> Value {
    let Some(object) = input.as_object() else {
        return invalid("The request must be an object.");
    };
    if object.get("consent") != Some(&Value::Bool(true)) {
        return invalid("consent: true is required; session digests go to the model provider.");
    }
    let Some(scan_id) = object.get("scanId").and_then(Value::as_str) else {
        return invalid("scanId is required.");
    };
    let Some(report) = shared.scan_report(scan_id) else {
        return invalid(format!("Unknown scan {scan_id}."));
    };
    let Some(model) = object
        .get("model")
        .and_then(Value::as_str)
        .filter(|model| model.contains('/'))
    else {
        return invalid("model must be provider/model.");
    };
    let model = match shared.resolve_model(model) {
        Ok(model) => model,
        Err(reason) => return unavailable(reason),
    };
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return unavailable("No async runtime is running.");
    };
    let understand_id = format!("u-{}", uuid::Uuid::new_v4());
    let control = RunControl::default();
    shared.track_run(&understand_id, control.clone());
    let base = json!({"understandId": understand_id, "scanId": scan_id});
    let shared = Arc::clone(shared);
    let id = understand_id.clone();
    runtime.spawn(async move {
        let started = Instant::now();
        let progress = |bytes: usize, progress: Progress| {
            understand_event(&emit, &base, bytes, started, progress_event(&progress));
        };
        let result = understand(
            id.clone(),
            &report.digests,
            model.as_ref(),
            shared.limits,
            &control,
            &progress,
        )
        .await;
        let mut done = json!({"kind": "done", "candidates": result.candidates.len()});
        if result.fallback {
            done["fallback"] = json!("scan_only");
        }
        if result.stopped {
            done["stopped"] = json!(true);
        }
        if !result.fallback {
            shared.candidates.insert(&id, result.candidates.clone());
        }
        shared.forget_run(&id);
        understand_event(&emit, &base, result.bytes_read, started, done);
    });
    json!({"understandId": understand_id})
}

/// `omo.onboarding.understand.skip` / `.stop`.
pub fn control_understand(shared: &Shared, input: &Value, stop: bool) -> Value {
    let Some(id) = input.get("understandId").and_then(Value::as_str) else {
        return unavailable("understandId is required.");
    };
    let Some(control) = shared.run_control(id) else {
        return unavailable(format!("No understanding {id} is running."));
    };
    if stop {
        control.stop();
        return json!({"understandId": id, "stopped": true});
    }
    let Some(project) = input.get("project").and_then(Value::as_str) else {
        return unavailable("project is required.");
    };
    control.skip(project);
    json!({"understandId": id, "project": project, "skipped": true})
}

struct DesktopScope {
    homes: Vec<(Source, PathBuf)>,
    excluded: Vec<PathBuf>,
}

fn desktop_scope(object: &Map<String, Value>) -> Result<DesktopScope, String> {
    let homes = homes(object)?;
    let mut excluded: Vec<PathBuf> = string_list(object, "excludedDirectories")?
        .into_iter()
        .map(PathBuf::from)
        .collect();
    excluded.extend(
        string_list(object, "managedWorktreeDirectories")?
            .into_iter()
            .map(PathBuf::from),
    );
    Ok(DesktopScope { homes, excluded })
}

fn scoped_options(template: &ScanOptions, scope: DesktopScope) -> ScanOptions {
    let mut options = template.clone();
    options.homes = scope.homes;
    options.excluded.extend(scope.excluded);
    options
}

/// `omo.onboarding.projects`.
pub async fn projects(shared: Arc<Shared>, input: Value) -> Value {
    let Some(object) = input.as_object() else {
        return unavailable("The request must be an object.");
    };
    let scope = match desktop_scope(object) {
        Ok(scope) => scope,
        Err(reason) => return unavailable(reason),
    };
    let imported: Vec<(String, PathBuf)> = match object.get("importedProjects") {
        None => Vec::new(),
        Some(Value::Array(items)) => {
            let parsed: Option<Vec<(String, PathBuf)>> = items
                .iter()
                .map(|item| {
                    Some((
                        item.get("id")?.as_str()?.to_owned(),
                        PathBuf::from(item.get("workspaceRoot")?.as_str()?),
                    ))
                })
                .collect();
            match parsed {
                Some(parsed) => parsed,
                None => {
                    return unavailable("importedProjects must be a list of {id, workspaceRoot}.");
                }
            }
        }
        Some(_) => return unavailable("importedProjects must be a list of {id, workspaceRoot}."),
    };
    let mut options = scoped_options(&shared.tour.config.scan, scope);
    options.max_digests = Some(0);
    let scan_id = format!("projects-{}", uuid::Uuid::new_v4());
    let report = match tokio::task::spawn_blocking(move || scan(&scan_id, &options)).await {
        Ok(report) => report,
        Err(error) => return unavailable(error.to_string()),
    };
    let list: Vec<Value> = report
        .project_list
        .iter()
        .map(|project: &Project| {
            let mut value = project.to_json();
            value["importedProjectId"] = imported
                .iter()
                .find(|(_, root)| *root == project.path)
                .map_or(Value::Null, |(id, _)| json!(id));
            value
        })
        .collect();
    json!({"projects": list})
}

fn identity(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Object(object) => {
            let source = object.get("source")?.as_str()?;
            let id = ["sessionId", "providerSessionId", "id"]
                .iter()
                .find_map(|key| object.get(*key).and_then(Value::as_str))?;
            Some(format!("{source}:{id}"))
        }
        _ => None,
    }
}

/// `omo.onboarding.sessions`: answers `{scanId}`, then one outcome event per transcript of the
/// workspace and a final `done` event.
pub fn start_sessions(shared: &Arc<Shared>, input: &Value, emit: Emitter) -> Value {
    let Some(object) = input.as_object() else {
        return unavailable("The request must be an object.");
    };
    let Some(root) = object
        .get("workspaceRoot")
        .and_then(Value::as_str)
        .filter(|root| !root.is_empty())
    else {
        return unavailable("workspaceRoot is required.");
    };
    let scope = match desktop_scope(object) {
        Ok(scope) => scope,
        Err(reason) => return unavailable(reason),
    };
    let completed: BTreeSet<String> = match object.get("completed") {
        None => BTreeSet::new(),
        Some(Value::Array(items)) => match items.iter().map(identity).collect::<Option<_>>() {
            Some(completed) => completed,
            None => return unavailable("completed must be a list of transcript identities."),
        },
        Some(_) => return unavailable("completed must be a list of transcript identities."),
    };
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return unavailable("No async runtime is running.");
    };
    let mut options = scoped_options(&shared.tour.config.scan, scope);
    options.workspace_root = Some(PathBuf::from(root));
    let scan_id = format!("sessions-{}", uuid::Uuid::new_v4());
    let id = scan_id.clone();
    runtime.spawn(async move {
        let outcomes = tokio::task::spawn_blocking(move || session_outcomes(&options, &completed))
            .await
            .unwrap_or_default();
        for outcome in outcomes {
            emit(
                SESSIONS_EVENT,
                json!({"scanId": id, "kind": "outcome", "outcome": outcome}),
            );
        }
        emit(SESSIONS_EVENT, json!({"scanId": id, "kind": "done"}));
    });
    json!({"scanId": scan_id})
}

fn session_outcomes(options: &ScanOptions, completed: &BTreeSet<String>) -> Vec<Value> {
    let mut outcomes = Vec::new();
    let mut seen = BTreeSet::new();
    for (source, home) in &options.homes {
        let Ok((transcripts, _)) = list_transcripts(
            *source,
            home,
            options.window_days,
            options.limits.per_source,
        ) else {
            continue;
        };
        for transcript in transcripts {
            let path = transcript.path.to_string_lossy().into_owned();
            let Some((cwd, session_id)) = read_meta(&transcript, &options.limits) else {
                outcomes.push(json!({
                    "_tag": "Skipped",
                    "source": source.as_str(),
                    "transcriptPath": path,
                    "reason": "unreadable",
                }));
                continue;
            };
            if !options.is_project_dir(&PathBuf::from(&cwd)) {
                continue;
            }
            let key = format!("{}:{session_id}", source.as_str());
            let base = json!({
                "source": source.as_str(),
                "sessionId": session_id,
                "transcriptPath": path,
            });
            let tagged = |tag: &str, extra: Value| {
                let mut outcome = base.clone();
                outcome["_tag"] = json!(tag);
                if let (Some(outcome), Value::Object(extra)) = (outcome.as_object_mut(), extra) {
                    outcome.extend(extra);
                }
                outcome
            };
            if completed.contains(&key) {
                outcomes.push(tagged("AlreadyImported", json!({})));
            } else if !seen.insert(key) {
                outcomes.push(tagged("Duplicate", json!({})));
            } else {
                match digest(&transcript, options) {
                    Some(digest) => outcomes.push(tagged(
                        "Importable",
                        json!({"digest": serde_json::to_value(&digest).unwrap_or(Value::Null)}),
                    )),
                    None => outcomes.push(tagged("Skipped", json!({"reason": "empty"}))),
                }
            }
        }
    }
    outcomes
}
