//! The reflection lane: a child agent revises memory in a git worktree, and the result is merged
//! back when it validates.
//!
//! Behaviour spec: `docs/cleanroom/specs/memory-engine.md` §8. When to reserve a run is
//! [`crate::reflection_machine`]; the persisted reservation is
//! [`crate::reflection_reservation::ReservationStore`]; the per-conversation progress is
//! [`crate::cursor`]. This module captures snapshots, runs a reserved run end to end, and backs
//! `mhc memory run-lane`.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::cursor::{
    ReflectionTranscriptState, TranscriptEntry, capture_cursor_snapshot_with_max_bytes,
    count_completed_steps, derive_state, initial_reflection_state, parse_state,
};
use crate::engine::{
    EngineConfig, LANE_ENV, MemoryStore, Turn, acquire_lock, now_iso, read_session_file,
    write_atomic,
};
use crate::reflection::{DreamPeoplePolicy, DreamPolicy, RunRecord};
use crate::reflection_machine::{
    CapturedConversation, DreamOrigin, EvaluationAction, JournalSnapshot, MachineState,
    ReflectionEvent, ReflectionOutcome, ReflectionRequest, ReflectionTrigger, ReservedRun,
    TriggerConfig,
};
use crate::reflection_reservation::{ReservationPaths, ReservationResult, ReservationStore};

/// Snapshot budget and dream-pressure threshold.
pub const SNAPSHOT_MAX_BYTES: u64 = 2 * 1024 * 1024;
/// Most conversation text one run reads.
pub const MAX_PAYLOAD_CHARS: usize = 150_000;
const BRANCH_PREFIX: &str = "memory-run/";
const SCHEDULER_WAIT: Duration = Duration::from_secs(5);

/// One finished run, as `run-lane` prints it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunReport {
    pub run_id: String,
    pub trigger: String,
    pub outcome: ReflectionOutcome,
}

impl RunReport {
    pub fn line(&self) -> String {
        format!("{} {} {}", self.run_id, self.trigger, self.outcome)
    }
}

/// How the reflection child ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChildExit {
    Exited { success: bool },
    TimedOut,
    StartFailed(String),
}

/// Everything a reflection child is started with.
#[derive(Clone, Debug)]
pub struct ChildLaunch {
    pub worktree: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub timeout: Duration,
    /// Where the child's stderr goes.
    pub log: PathBuf,
    /// Where the child's stdout goes; may equal `log`.
    pub output: PathBuf,
    /// An argv prefix the child runs under (the OS sandbox); empty starts it directly.
    pub wrapper: Vec<String>,
}

/// Starts the reflection child; tests substitute one that edits the worktree directly.
pub trait ReflectionChild: Send + Sync {
    fn run(&self, launch: &ChildLaunch) -> ChildExit;
}

/// The real child: an `mhc` executable in print mode.
pub struct ProcessChild {
    pub executable: PathBuf,
}

impl ReflectionChild for ProcessChild {
    fn run(&self, launch: &ChildLaunch) -> ChildExit {
        let err = match std::fs::File::create(&launch.log) {
            Ok(file) => file,
            Err(error) => return ChildExit::StartFailed(error.to_string()),
        };
        let out = if launch.output == launch.log {
            err.try_clone()
        } else {
            std::fs::File::create(&launch.output)
        };
        let Ok(log) = out else {
            return ChildExit::StartFailed("cannot open the child output".to_owned());
        };
        let mut command = match launch.wrapper.split_first() {
            Some((program, prefix)) => {
                let mut command = Command::new(program);
                command.args(prefix).arg(&self.executable);
                command
            }
            None => Command::new(&self.executable),
        };
        command
            .args(&launch.args)
            .current_dir(&launch.worktree)
            .envs(launch.env.iter().map(|(key, value)| (key, value)))
            .stdin(Stdio::null())
            .stdout(log)
            .stderr(err);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => return ChildExit::StartFailed(error.to_string()),
        };
        match wait_timeout::ChildExt::wait_timeout(&mut child, launch.timeout) {
            Ok(Some(status)) => ChildExit::Exited {
                success: status.success(),
            },
            Ok(None) => {
                let _ignored = child.kill();
                let _ignored = child.wait();
                ChildExit::TimedOut
            }
            Err(error) => ChildExit::StartFailed(error.to_string()),
        }
    }
}

fn trigger_name(trigger: ReflectionTrigger) -> String {
    serde_json::to_value(trigger)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn trigger_config(config: &EngineConfig) -> TriggerConfig {
    TriggerConfig {
        step_count: Some(
            usize::try_from(config.number("/reflection/trigger/step_count", 25)).unwrap_or(25),
        ),
        on_compaction: Some(config.flag("/reflection/trigger/on_compaction", true)),
        snapshot_max_bytes: Some(SNAPSHOT_MAX_BYTES),
    }
}

fn reservations(store: &MemoryStore, config: &EngineConfig) -> ReservationStore {
    ReservationStore::new(
        ReservationPaths::under(&store.paths.reflection),
        trigger_config(config),
    )
}

fn scheduler_lock(store: &MemoryStore) -> Result<crate::engine::WriterGuard, String> {
    acquire_lock(
        &crate::locks::reflection_scheduler_lock_path(&store.paths.locks),
        "memory-reflection-scheduler",
        SCHEDULER_WAIT,
    )
}

/// A session's entries as reflection transcript entries: user and assistant text.
pub fn transcript_entries(entries: &[Value]) -> Vec<TranscriptEntry> {
    let stamps: BTreeMap<&str, &str> = entries
        .iter()
        .filter_map(|entry| {
            Some((
                entry.get("id")?.as_str()?,
                entry.get("timestamp").and_then(Value::as_str).unwrap_or(""),
            ))
        })
        .collect();
    crate::engine::conversation_turns(entries)
        .into_iter()
        .map(|turn| TranscriptEntry {
            captured_at: stamps
                .get(turn.id.as_str())
                .copied()
                .unwrap_or("")
                .to_owned(),
            source_line_id: turn.id.clone(),
            source_message_id: turn.id,
            kind: turn.role,
            text: Some(turn.text),
        })
        .collect()
}

fn journal_path(store: &MemoryStore, session: &str) -> PathBuf {
    store.paths.reflection_sessions.join(format!(
        "{}.json",
        crate::ledger::sanitize_session_filename(session)
    ))
}

/// The stored progress of one conversation.
pub fn read_journal_state(store: &MemoryStore, session: &str) -> ReflectionTranscriptState {
    std::fs::read_to_string(journal_path(store, session))
        .ok()
        .and_then(|text| parse_state(&text).ok())
        .unwrap_or_else(initial_reflection_state)
}

fn write_journal_state(store: &MemoryStore, session: &str, state: &ReflectionTranscriptState) {
    let path = journal_path(store, session);
    let written = serde_json::to_vec_pretty(state)
        .map_err(|error| error.to_string())
        .and_then(|bytes| write_atomic(&path, &bytes));
    if let Err(error) = written {
        crate::engine::warn(&format!("memory reflection journal: {error}"));
    }
}

fn journal(store: &MemoryStore, session: &str, entries: &[Value]) -> JournalSnapshot {
    let transcript = transcript_entries(entries);
    let state = derive_state(&read_journal_state(store, session), &transcript);
    write_journal_state(store, session, &state);
    JournalSnapshot {
        conversation_id: session.to_owned(),
        snapshot: capture_cursor_snapshot_with_max_bytes(
            &transcript,
            &state,
            Some(SNAPSHOT_MAX_BYTES),
        ),
        state,
    }
}

/// Record an accepted compaction for the session (§8.1).
pub fn note_compaction(store: &MemoryStore, session: &str) {
    let mut state = read_journal_state(store, session);
    state.pending_compaction = Some(true);
    write_journal_state(store, session, &state);
}

fn dream_too_recent(store: &MemoryStore, config: &EngineConfig) -> bool {
    let hours = config.number("/dream/min_hours_between", 24);
    let Some(last) = std::fs::read_to_string(store.paths.runtime.join("dream/state.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value.get("last_dream_at")?.as_str().map(str::to_owned))
        .and_then(|at| crate::time_format::parse_millis(&at))
    else {
        return false;
    };
    let now = chrono::Utc::now().timestamp_millis();
    now - last
        < i64::try_from(hours)
            .unwrap_or(i64::MAX)
            .saturating_mul(3_600_000)
}

fn ensure_dream_policy(store: &MemoryStore, config: &EngineConfig) {
    let path = store.paths.reflection.join("dream-policy.json");
    if path.exists() {
        return;
    }
    let policy = DreamPolicy {
        version: 1,
        people: DreamPeoplePolicy {
            enabled: config.flag("/people/enabled", false),
            max_entries: usize::try_from(config.number("/people/max_entries", 40)).unwrap_or(40),
            max_entry_chars: usize::try_from(config.number("/people/max_entry_chars", 200))
                .unwrap_or(200),
        },
    };
    let written = serde_json::to_vec_pretty(&policy)
        .map_err(|error| error.to_string())
        .and_then(|bytes| write_atomic(&path, &bytes));
    if let Err(error) = written {
        crate::engine::warn(&format!("memory dream policy: {error}"));
    }
}

/// Other conversations of this identity, newest first, within the dream's size limits.
fn dream_conversations(
    store: &MemoryStore,
    config: &EngineConfig,
    sessions_dir: Option<&Path>,
    current: &str,
) -> Vec<CapturedConversation> {
    let max = usize::try_from(config.number("/dream/auto_select_max", 5)).unwrap_or(5);
    let max_chars =
        usize::try_from(config.number("/dream/auto_select_max_chars", 150_000)).unwrap_or(150_000);
    let Some(dir) = sessions_dir else {
        return Vec::new();
    };
    let Ok(listing) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = listing
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .filter_map(|path| Some((std::fs::metadata(&path).ok()?.modified().ok()?, path)))
        .collect();
    files.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    let mut out = Vec::new();
    let mut used = 0usize;
    for (_, path) in files {
        if out.len() + 1 >= max {
            break;
        }
        let Some((id, entries)) = read_session_file(&path) else {
            continue;
        };
        if id == current {
            continue;
        }
        let transcript = transcript_entries(&entries);
        let state = derive_state(&read_journal_state(store, &id), &transcript);
        let Some(snapshot) =
            capture_cursor_snapshot_with_max_bytes(&transcript, &state, Some(SNAPSHOT_MAX_BYTES))
        else {
            continue;
        };
        let size: usize = snapshot
            .entries
            .iter()
            .map(|entry| entry.text.as_deref().map_or(0, str::len))
            .sum();
        if used + size > max_chars {
            continue;
        }
        used += size;
        out.push(CapturedConversation {
            conversation_id: id,
            snapshot,
        });
    }
    out
}

fn widen_dream(
    store: &MemoryStore,
    config: &EngineConfig,
    request: &mut ReflectionRequest,
    sessions_dir: Option<&Path>,
    current: &str,
) {
    ensure_dream_policy(store, config);
    for captured in dream_conversations(store, config, sessions_dir, current) {
        if !request.conversation_ids.contains(&captured.conversation_id) {
            request
                .conversation_ids
                .push(captured.conversation_id.clone());
            request.snapshots.push(captured);
        }
    }
}

fn reserve(
    store: &MemoryStore,
    config: &EngineConfig,
    request: ReflectionRequest,
) -> Result<ReservationResult, String> {
    let _guard = scheduler_lock(store)?;
    reservations(store, config)
        .reserve(request)
        .map_err(|error| error.to_string())
}

/// Record the model the lane child should use when no category model is configured.
pub fn remember_session_model(store: &MemoryStore, model: Option<&str>) {
    let Some(model) = model else { return };
    let path = store.paths.reflection.join("lane.json");
    let written = write_atomic(
        &path,
        serde_json::json!({ "model": model }).to_string().as_bytes(),
    );
    if let Err(error) = written {
        crate::engine::warn(&format!("memory lane settings: {error}"));
    }
}

/// A completed agent step: update the journal and reserve when the machine says so (§8.1).
pub fn on_settled(
    store: &MemoryStore,
    config: &EngineConfig,
    session: &str,
    entries: &[Value],
    sessions_dir: Option<&Path>,
) -> Result<Option<ReservationResult>, String> {
    let snapshot = journal(store, session, entries);
    let reservation = {
        let _guard = scheduler_lock(store)?;
        reservations(store, config)
            .read_state()
            .map_err(|error| error.to_string())?
    };
    let evaluated = crate::reflection_machine::evaluate_transitions(
        MachineState {
            journal: snapshot,
            reservation,
            config: trigger_config(config),
        },
        ReflectionEvent::Settled { success: true },
    );
    let EvaluationAction::Reserve(mut request) = evaluated.action else {
        return Ok(None);
    };
    if request.trigger == ReflectionTrigger::Dream {
        if !config.flag("/dream/enabled", true) || dream_too_recent(store, config) {
            return Ok(None);
        }
        widen_dream(store, config, &mut request, sessions_dir, session);
    }
    reserve(store, config, request).map(Some)
}

/// `/reflect [focus]`: a manual run for the current conversation.
pub fn request_reflection(
    store: &MemoryStore,
    config: &EngineConfig,
    session: &str,
    entries: &[Value],
    focus: Option<String>,
) -> Result<ReservationResult, String> {
    let evaluated = crate::reflection_machine::evaluate_transitions(
        MachineState {
            journal: journal(store, session, entries),
            reservation: Default::default(),
            config: trigger_config(config),
        },
        ReflectionEvent::Manual {
            focus,
            recent_n: None,
            conversation_ids: None,
        },
    );
    match evaluated.action {
        EvaluationAction::Reserve(request) => reserve(store, config, request),
        EvaluationAction::None => Err("nothing to reflect on".to_owned()),
    }
}

/// A dream over this and other recent conversations; `None` when an automatic dream is too soon.
pub fn request_dream(
    store: &MemoryStore,
    config: &EngineConfig,
    session: &str,
    entries: &[Value],
    sessions_dir: Option<&Path>,
    origin: DreamOrigin,
    focus: Option<String>,
) -> Result<Option<ReservationResult>, String> {
    if origin.is_automatic() && dream_too_recent(store, config) {
        return Ok(None);
    }
    let current = journal(store, session, entries);
    let mut request = ReflectionRequest {
        trigger: ReflectionTrigger::Dream,
        origin: Some(origin),
        conversation_ids: vec![session.to_owned()],
        snapshots: current
            .snapshot
            .map(|snapshot| CapturedConversation {
                conversation_id: session.to_owned(),
                snapshot,
            })
            .into_iter()
            .collect(),
        focus,
        recent_n: None,
        target_doc: None,
    };
    widen_dream(store, config, &mut request, sessions_dir, session);
    if origin.is_automatic() && request.snapshots.is_empty() {
        return Ok(None);
    }
    reserve(store, config, request).map(Some)
}

fn payload(request: &ReflectionRequest) -> String {
    let mut all: Vec<(String, Turn)> = Vec::new();
    for captured in &request.snapshots {
        for entry in &captured.snapshot.entries {
            if let Some(text) = &entry.text {
                all.push((
                    captured.conversation_id.clone(),
                    Turn {
                        id: entry.source_message_id.clone(),
                        role: entry.kind.clone(),
                        text: text.clone(),
                    },
                ));
            }
        }
    }
    let mut kept = Vec::new();
    let mut used = 0usize;
    for (conversation, turn) in all.into_iter().rev() {
        let size = turn.text.chars().count() + turn.role.len() + 4;
        if used + size > MAX_PAYLOAD_CHARS {
            break;
        }
        used += size;
        kept.push((conversation, turn));
    }
    kept.reverse();
    let mut grouped: Vec<(String, Vec<Turn>)> = Vec::new();
    for (conversation, turn) in kept {
        match grouped.last_mut() {
            Some((id, turns)) if *id == conversation => turns.push(turn),
            _ => grouped.push((conversation, vec![turn])),
        }
    }
    if grouped.is_empty() {
        return "(There is no new conversation text for this run.)\n".to_owned();
    }
    grouped
        .iter()
        .map(|(id, turns)| {
            format!(
                "## Conversation {id}\n\n{}",
                crate::engine::render_turns(turns)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn instructions(request: &ReflectionRequest) -> String {
    let mut text = String::from(
        "# Memory reflection\n\n\
         You are maintaining your own long-term memory. The current directory is a scratch copy of \
         your memory repository; edit the files in it directly with your file tools.\n\n\
         1. Read conversations.md (its path is in the task) to see what happened.\n\
         2. Keep what will still matter later: lessons about the project or the work go into \
         notes/ or reference/; reactions from the person, reviewers or tests to how you behaved go \
         as dated lines into reference/self/observations.md.\n\
         3. Rewrite system/self-aware.md so it summarises those observations.\n\
         4. Record only what the conversations show. Never put words in the person's mouth.\n\
         5. Every memory file keeps its frontmatter with a one-line description. Never write \
         passwords, keys or tokens.\n\
         6. Do not run git; the changes are collected for you.\n\
         7. Finish by printing one line that summarises what you changed.\n",
    );
    if let Some(focus) = request
        .focus
        .as_deref()
        .filter(|focus| !focus.trim().is_empty())
    {
        text.push_str(&format!("\nPay particular attention to: {focus}\n"));
    }
    if request.trigger == ReflectionTrigger::Dream {
        text.push_str(
            "\nThis run covers several conversations. Look for patterns that recur across them \
             rather than details of any single one.\n",
        );
    }
    text
}

/// The session model last recorded for this identity.
pub fn recorded_session_model(store: &MemoryStore) -> Option<String> {
    std::fs::read_to_string(store.paths.reflection.join("lane.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value.get("model")?.as_str().map(str::to_owned))
}

fn child_model(store: &MemoryStore, config: &EngineConfig) -> Option<String> {
    let category = config
        .text("/reflection/category")
        .unwrap_or_else(|| "quick".to_owned());
    config
        .category_model(&category)
        .or_else(|| recorded_session_model(store))
}

fn remove_worktree(store: &MemoryStore, worktree: &Path, branch: &str) {
    let path = worktree.to_string_lossy().into_owned();
    let removed = store
        .git(&["worktree", "remove", "--force", &path])
        .is_ok_and(|output| output.success);
    if !removed && worktree.exists() {
        let _ignored = std::fs::remove_dir_all(worktree);
    }
    let _ignored = store.git(&["worktree", "prune"]);
    let _ignored = store.git(&["branch", "-D", branch]);
}

fn changed_paths(store: &MemoryStore, worktree: &Path) -> Result<BTreeSet<String>, String> {
    let mut paths = BTreeSet::new();
    for entry in store.status_in(worktree, &[])? {
        paths.insert(entry.path);
        if let Some(from) = entry.from {
            paths.insert(from);
        }
    }
    Ok(paths)
}

fn invalid_changes(store: &MemoryStore, worktree: &Path, paths: &BTreeSet<String>) -> Vec<String> {
    let mut problems = Vec::new();
    for path in paths {
        if let Err(error) = crate::engine_tools::confined(worktree, path) {
            problems.push(error);
            continue;
        }
        if crate::engine_tools::read_only(store, worktree, path) {
            problems.push(format!("{path}: the file is read-only"));
        }
        if path == "system/persona.md" && !worktree.join(path).exists() {
            problems.push(format!("{path}: the persona may not be deleted"));
        }
    }
    problems.extend(crate::engine_tools::validate_results(worktree, paths));
    problems
}

struct Executed {
    outcome: ReflectionOutcome,
    files_changed: usize,
    sandboxed: bool,
    detail: Option<String>,
}

impl Executed {
    fn new(outcome: ReflectionOutcome, files_changed: usize) -> Self {
        Self {
            outcome,
            files_changed,
            sandboxed: false,
            detail: None,
        }
    }
}

/// `memory.reflection.merge: integration` keeps the run branch for a manual merge (§12).
fn integration_merge(config: &EngineConfig) -> bool {
    config.text("/reflection/merge").as_deref() == Some("integration")
}

/// The branch a run commits on.
pub fn run_branch(run_id: &str) -> String {
    format!("{BRANCH_PREFIX}{run_id}")
}

fn execute(
    store: &MemoryStore,
    config: &EngineConfig,
    child: &dyn ReflectionChild,
    run: &ReservedRun,
    model: Option<&str>,
    sandbox: &dyn crate::sandbox::SandboxHost,
) -> Executed {
    let failed = |files_changed| Executed::new(ReflectionOutcome::Failed, files_changed);
    let trigger = trigger_name(run.request.trigger);
    let branch = format!("{BRANCH_PREFIX}{}", run.run_id);
    let worktree = store.paths.worktrees.join(&run.run_id);
    let run_dir = store.paths.reflection.join("runs").join(&run.run_id);
    if std::fs::create_dir_all(&run_dir).is_err() {
        return failed(0);
    }
    remove_worktree(store, &worktree, &branch);
    let added = store
        .writer_lock("memory-reflection-worktree")
        .and_then(|_guard| {
            let path = worktree.to_string_lossy().into_owned();
            store.git_ok(
                &store.paths.repo,
                &["worktree", "add", "-q", "-b", &branch, &path, "HEAD"],
            )
        });
    if let Err(error) = added {
        crate::engine::warn(&format!("memory reflection {}: {error}", run.run_id));
        return failed(0);
    }
    let conversations = run_dir.join("conversations.md");
    let instructions_file = run_dir.join("instructions.md");
    let written = std::fs::write(&conversations, payload(&run.request))
        .and_then(|()| std::fs::write(&instructions_file, instructions(&run.request)));
    if written.is_err() {
        return failed(0);
    }
    let mut args = vec![
        "-p".to_owned(),
        "--mode".to_owned(),
        "text".to_owned(),
        "--session-dir".to_owned(),
        run_dir.join("session").to_string_lossy().into_owned(),
    ];
    if let Some(model) = model {
        args.push("--model".to_owned());
        args.push(model.to_owned());
    }
    args.push("--append-system-prompt".to_owned());
    args.push(instructions_file.to_string_lossy().into_owned());
    args.push("--".to_owned());
    args.push(format!(
        "Reflect on the conversations in {} and update the memory files in this directory as \
         your instructions describe.",
        conversations.display()
    ));
    let depth = std::env::var("MHC_TASK_DEPTH")
        .ok()
        .and_then(|value| value.trim().parse::<u32>().ok())
        .unwrap_or(0);
    let mut env = vec![
        (LANE_ENV.to_owned(), "reflection".to_owned()),
        ("MHC_TASK_DEPTH".to_owned(), (depth + 1).to_string()),
    ];
    let writable = [
        worktree.clone(),
        store.paths.repo.join(".git"),
        run_dir.clone(),
    ];
    let mut sandboxed = false;
    let mut detail = None;
    let mut wrapper = Vec::new();
    match crate::sandbox::plan(
        crate::sandbox::SandboxMode::from_config(config),
        sandbox,
        &writable,
        &run_dir,
    ) {
        crate::sandbox::SandboxPlan::Plain => {}
        crate::sandbox::SandboxPlan::Wrapped { prefix, temp } => {
            wrapper = prefix;
            sandboxed = true;
            env.push(("TMPDIR".to_owned(), temp.to_string_lossy().into_owned()));
        }
        crate::sandbox::SandboxPlan::Unsandboxed { warning } => detail = Some(warning),
        crate::sandbox::SandboxPlan::Refused { reason } => {
            return Executed {
                detail: Some(reason),
                ..failed(0)
            };
        }
    }
    let launch = ChildLaunch {
        worktree: worktree.clone(),
        args,
        env,
        timeout: Duration::from_secs(config.number("/reflection/timeout_minutes", 15).max(1) * 60),
        log: run_dir.join("child.log"),
        output: run_dir.join("child.log"),
        wrapper,
    };
    let finish = |executed: Executed| Executed {
        sandboxed,
        detail: detail.clone(),
        ..executed
    };
    match child.run(&launch) {
        ChildExit::Exited { success: true } => {}
        ChildExit::Exited { success: false } | ChildExit::StartFailed(_) => {
            return finish(failed(0));
        }
        ChildExit::TimedOut => {
            return finish(Executed::new(ReflectionOutcome::TimedOut, 0));
        }
    }
    let paths = match changed_paths(store, &worktree) {
        Ok(paths) => paths,
        Err(_) => return finish(failed(0)),
    };
    if paths.is_empty() {
        return finish(Executed::new(ReflectionOutcome::NoChanges, 0));
    }
    let problems = invalid_changes(store, &worktree, &paths);
    if !problems.is_empty() {
        let _ignored = std::fs::write(run_dir.join("rejected.txt"), problems.join("\n"));
        return finish(failed(paths.len()));
    }
    let list: Vec<String> = paths.iter().cloned().collect();
    let message = format!(
        "reflection: {trigger} {}\n\nGenerated-By: memory reflection",
        run.run_id
    );
    if store.commit_paths_in(&worktree, &list, &message).is_err() {
        return finish(failed(paths.len()));
    }
    if integration_merge(config) {
        return finish(Executed::new(ReflectionOutcome::AwaitingMerge, paths.len()));
    }
    let merged = store
        .writer_lock("memory-reflection-merge")
        .and_then(|_guard| {
            if !store.status_in(&store.paths.repo, &list)?.is_empty() {
                return Ok(ReflectionOutcome::ParentDirty);
            }
            let subject = format!("merge(reflection): {trigger} {}", run.run_id);
            let merge = store.git(&["merge", "--no-ff", "--no-edit", "-m", &subject, &branch])?;
            if merge.success {
                return Ok(ReflectionOutcome::Merged);
            }
            let _ignored = store.git(&["merge", "--abort"]);
            Ok(ReflectionOutcome::MergeConflict)
        });
    Executed {
        outcome: merged.unwrap_or(ReflectionOutcome::Failed),
        files_changed: paths.len(),
        sandboxed,
        detail,
    }
}

fn previous_streak(store: &MemoryStore) -> usize {
    newest_record(store).map_or(0, |record| record.consecutive_failures)
}

/// The newest run record of this identity.
pub fn newest_record(store: &MemoryStore) -> Option<RunRecord> {
    let dir = store.paths.reflection.join("completions");
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|entry| RunRecord::parse(&std::fs::read_to_string(entry.path()).ok()?).ok())
        .max_by(|left, right| left.finished_at.cmp(&right.finished_at))
}

fn finalize_journals(store: &MemoryStore, run: &ReservedRun, at: &str) {
    for captured in &run.request.snapshots {
        let mut state = read_journal_state(store, &captured.conversation_id);
        let completed = count_completed_steps(&captured.snapshot.entries);
        state.reflected_through_message_id = Some(captured.snapshot.end_message_id.clone());
        state.reflected_completed_steps = state
            .total_completed_steps
            .min(state.reflected_completed_steps + completed);
        state.steps_since_last_successful_reflection = state
            .total_completed_steps
            .saturating_sub(state.reflected_completed_steps);
        state.last_reflection_succeeded_at = Some(at.to_owned());
        state.consecutive_failures = Some(0);
        if run.request.trigger == ReflectionTrigger::Compaction {
            state.pending_compaction = Some(false);
        }
        write_journal_state(store, &captured.conversation_id, &state);
    }
}

fn run_one(
    store: &MemoryStore,
    config: &EngineConfig,
    child: &dyn ReflectionChild,
    run: &ReservedRun,
    sandbox: &dyn crate::sandbox::SandboxHost,
) -> Result<RunReport, String> {
    let started = Instant::now();
    let started_at = now_iso();
    let model = child_model(store, config);
    let mut executed = execute(store, config, child, run, model.as_deref(), sandbox);
    let worktree = store.paths.worktrees.join(&run.run_id);
    let branch = run_branch(&run.run_id);
    if executed.outcome == ReflectionOutcome::AwaitingMerge {
        let path = worktree.to_string_lossy().into_owned();
        let _ignored = store.git(&["worktree", "remove", "--force", &path]);
        let _ignored = store.git(&["worktree", "prune"]);
        let hint = format!(
            "left on branch {branch} for a manual merge: run `git merge {branch}` in {}",
            store.paths.repo.display()
        );
        executed.detail = Some(match executed.detail.take() {
            Some(warning) => format!("{hint}; {warning}"),
            None => hint,
        });
    } else {
        remove_worktree(store, &worktree, &branch);
    }
    let finished_at = now_iso();
    let record = RunRecord {
        schema_version: 1,
        run_id: run.run_id.clone(),
        identity: store.identity.clone(),
        category: config
            .text("/reflection/category")
            .unwrap_or_else(|| "quick".to_owned()),
        model: model.unwrap_or_default(),
        conversation_ids: run.request.conversation_ids.clone(),
        trigger: run.request.trigger,
        origin: run.request.origin,
        outcome: executed.outcome,
        started_at,
        finished_at: finished_at.clone(),
        duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        files_changed: executed.files_changed,
        consecutive_failures: RunRecord::streak_after(previous_streak(store), executed.outcome),
        sandboxed: executed.sandboxed,
        detail: executed.detail.clone(),
    };
    let completions = store.paths.reflection.join("completions");
    let rendered = record.render().map_err(|error| error.to_string())?;
    write_atomic(
        &completions.join(format!("{}.json", run.run_id)),
        rendered.as_bytes(),
    )?;
    let journals: BTreeMap<String, JournalSnapshot> = run
        .request
        .conversation_ids
        .iter()
        .chain(
            reservations(store, config)
                .read_state()
                .ok()
                .and_then(|state| state.pending)
                .map(|pending| pending.request.conversation_ids)
                .unwrap_or_default()
                .iter(),
        )
        .map(|id| {
            (
                id.clone(),
                JournalSnapshot {
                    conversation_id: id.clone(),
                    state: read_journal_state(store, id),
                    snapshot: None,
                },
            )
        })
        .collect();
    {
        let _guard = scheduler_lock(store)?;
        reservations(store, config)
            .complete(&run.run_id, executed.outcome, &journals)
            .map_err(|error| error.to_string())?;
    }
    if matches!(
        executed.outcome,
        ReflectionOutcome::Merged | ReflectionOutcome::NoChanges | ReflectionOutcome::AwaitingMerge
    ) {
        finalize_journals(store, run, &finished_at);
    }
    if run.request.trigger == ReflectionTrigger::Dream {
        let _ignored = crate::reflection_reservation::write_dream_state(
            &store.paths.runtime,
            &finished_at,
            &run.run_id,
        );
    }
    let event = match executed.outcome {
        ReflectionOutcome::Merged | ReflectionOutcome::AwaitingMerge => {
            crate::receipts::ReceiptEvent::Committed
        }
        ReflectionOutcome::NoChanges => crate::receipts::ReceiptEvent::NoChange,
        ReflectionOutcome::ParentDirty | ReflectionOutcome::MergeConflict => {
            crate::receipts::ReceiptEvent::RolledBack
        }
        _ => crate::receipts::ReceiptEvent::Failed,
    };
    let trigger = trigger_name(run.request.trigger);
    let kind = if run.request.trigger == ReflectionTrigger::Dream {
        "dream"
    } else {
        "reflection"
    };
    store.append_receipt(
        &crate::receipts::Receipt::new(
            crate::receipts::ReceiptKind::Run {
                kind: kind.to_owned(),
                run_id: run.run_id.clone(),
                trigger: trigger.clone(),
                generation: 1,
            },
            event,
            &finished_at,
            &crate::host_identity::hostname(),
            std::process::id(),
        )
        .with_detail(&match &executed.detail {
            Some(detail) => format!("{}: {detail}", executed.outcome),
            None => executed.outcome.to_string(),
        }),
    );
    if executed.outcome == ReflectionOutcome::Merged {
        store.push_in_background(config);
    }
    Ok(RunReport {
        run_id: run.run_id.clone(),
        trigger,
        outcome: executed.outcome,
    })
}

/// Whether a run left a worktree or branch behind.
fn has_leftovers(store: &MemoryStore, run_id: &str) -> bool {
    let branch = format!("{BRANCH_PREFIX}{run_id}");
    store.paths.worktrees.join(run_id).exists()
        || store
            .git(&[
                "rev-parse",
                "--verify",
                "-q",
                &format!("refs/heads/{branch}"),
            ])
            .is_ok_and(|output| output.success)
}

/// What to do with an active run before executing it.
#[derive(Debug, PartialEq, Eq)]
enum Takeover {
    /// A fresh run, or the leftovers of a run whose launcher is gone (now removed).
    Run,
    /// The run may still be executing elsewhere; leave it alone.
    Leave(String),
}

/// Decide whether this process may execute `run` (§8.2 recovery).
///
/// Leftovers mean an earlier executor started the run. Only a launcher proven gone by
/// [`crate::stale_holder::classify_reflection_launcher`] lets them be removed and the run re-executed;
/// a live or uncheckable launcher may still be working on it.
fn takeover(
    store: &MemoryStore,
    run_id: &str,
    probe: &dyn crate::stale_holder::ReflectionLockProbe,
) -> Takeover {
    if !has_leftovers(store, run_id) {
        return Takeover::Run;
    }
    match crate::stale_holder::classify_reflection_launcher(&store.paths.reflection, probe) {
        crate::stale_holder::LauncherVerdict::Gone { .. } => {
            remove_worktree(
                store,
                &store.paths.worktrees.join(run_id),
                &format!("{BRANCH_PREFIX}{run_id}"),
            );
            Takeover::Run
        }
        crate::stale_holder::LauncherVerdict::Live { .. } => {
            Takeover::Leave(format!("run {run_id} is still held by a live launcher"))
        }
        crate::stale_holder::LauncherVerdict::Stuck { reason, .. } => {
            Takeover::Leave(format!("run {run_id} cannot be recovered: {reason}"))
        }
        crate::stale_holder::LauncherVerdict::None => Takeover::Run,
    }
}

/// Record this process as the one executing the active run, so a crash is detectable later.
fn claim_active(store: &MemoryStore, config: &EngineConfig, run_id: &str) -> Result<(), String> {
    let _guard = scheduler_lock(store)?;
    let mut state = reservations(store, config)
        .read_state()
        .map_err(|error| error.to_string())?;
    let Some(active) = state.active.as_mut().filter(|run| run.run_id == run_id) else {
        return Err(format!("run {run_id} is no longer active"));
    };
    let pid = std::process::id();
    active.launcher_pid = Some(pid);
    active.launcher_hostname = Some(crate::host_identity::hostname());
    active.launcher_process_start = {
        use crate::lock_record::LockHost;
        crate::host_identity::SystemLockHost.process_start(pid)
    };
    crate::reflection_reservation::write_state(
        &ReservationPaths::under(&store.paths.reflection),
        &state,
    )
    .map_err(|error| error.to_string())
}

/// Run the identity's active reservation, and every run it launches, to completion (§8.2, §8.4).
pub fn run_lane(
    store: &MemoryStore,
    config: &EngineConfig,
    child: &dyn ReflectionChild,
) -> Result<Vec<RunReport>, String> {
    run_lane_with(
        store,
        config,
        child,
        &crate::stale_holder::SystemReflectionLockProbe,
    )
}

fn run_lane_with(
    store: &MemoryStore,
    config: &EngineConfig,
    child: &dyn ReflectionChild,
    probe: &dyn crate::stale_holder::ReflectionLockProbe,
) -> Result<Vec<RunReport>, String> {
    run_lane_in(
        store,
        config,
        child,
        probe,
        &crate::sandbox::SystemSandboxHost,
    )
}

/// The machine-wide reflection slot directory (`memory.reflection.max_concurrent_runs`, §12).
pub fn reflection_slots_dir(store: &MemoryStore) -> PathBuf {
    store.memory_root().join("reflection-slots")
}

fn run_lane_in(
    store: &MemoryStore,
    config: &EngineConfig,
    child: &dyn ReflectionChild,
    probe: &dyn crate::stale_holder::ReflectionLockProbe,
    sandbox: &dyn crate::sandbox::SandboxHost,
) -> Result<Vec<RunReport>, String> {
    let mut reports = Vec::new();
    loop {
        let state = {
            let _guard = scheduler_lock(store)?;
            reservations(store, config)
                .read_state()
                .map_err(|error| error.to_string())?
        };
        let Some(active) = state.active else {
            return Ok(reports);
        };
        let Some(_slot) = crate::engine::take_slot(
            &reflection_slots_dir(store),
            config.number("/reflection/max_concurrent_runs", 1),
            "memory-reflection-slot",
        ) else {
            return Ok(reports);
        };
        let lock = crate::locks::run_finalization_lock_path(&store.paths.locks, &active.run_id)
            .map_err(|error| error.to_string())?;
        let Ok(_running) = acquire_lock(&lock, "memory-reflection-run", Duration::ZERO) else {
            return Ok(reports);
        };
        if let Takeover::Leave(reason) = takeover(store, &active.run_id, probe) {
            crate::engine::warn(&format!("memory reflection: {reason}"));
            return Ok(reports);
        }
        claim_active(store, config, &active.run_id)?;
        reports.push(run_one(store, config, child, &active, sandbox)?);
    }
}

/// The reservation, in one line.
pub fn reservation_line(store: &MemoryStore, config: &EngineConfig) -> String {
    match reservations(store, config).read_state() {
        Ok(state) => {
            let describe = |run: Option<&ReservedRun>| {
                run.map_or_else(
                    || "none".to_owned(),
                    |run| format!("{} ({})", run.run_id, trigger_name(run.request.trigger)),
                )
            };
            format!(
                "active {}, pending {}",
                describe(state.active.as_ref()),
                describe(state.pending.as_ref())
            )
        }
        Err(error) => format!("unreadable: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Writes(Vec<(&'static str, &'static str)>);

    impl ReflectionChild for Writes {
        fn run(&self, launch: &ChildLaunch) -> ChildExit {
            assert!(launch.env.iter().any(|(key, _)| key == LANE_ENV));
            for (path, text) in &self.0 {
                let target = launch.worktree.join(path);
                std::fs::create_dir_all(target.parent().expect("parent")).expect("dir");
                std::fs::write(target, text).expect("write");
            }
            ChildExit::Exited { success: true }
        }
    }

    fn store(dir: &Path) -> MemoryStore {
        let store = MemoryStore::new(dir, "proj-12345678");
        store.open().expect("open");
        store
    }

    fn entries() -> Vec<Value> {
        vec![
            serde_json::json!({"type": "message", "id": "u1", "message": {"role": "user", "content": "Please always run the tests before committing."}}),
            serde_json::json!({"type": "message", "id": "a1", "message": {"role": "assistant", "content": [{"type": "text", "text": "Understood, I will."}]}}),
        ]
    }

    fn branches(store: &MemoryStore) -> String {
        store
            .git_ok(&store.paths.repo, &["branch", "--list", "memory-run/*"])
            .expect("branches")
    }

    #[test]
    fn a_valid_note_from_the_child_is_merged() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let config = EngineConfig::default();
        let reserved =
            request_reflection(&store, &config, "s1", &entries(), None).expect("reserve");
        assert_eq!(reserved.status, "active");
        let child = Writes(vec![(
            "notes/testing.md",
            "---\ndescription: testing habits\n---\nRun the tests before committing.\n",
        )]);
        let reports = run_lane(&store, &config, &child).expect("run");
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].outcome, ReflectionOutcome::Merged);
        let subject = store
            .git_ok(&store.paths.repo, &["log", "-1", "--format=%s"])
            .expect("log");
        assert!(
            subject.starts_with("merge(reflection): manual "),
            "{subject}"
        );
        assert!(store.paths.repo.join("notes/testing.md").is_file());
        assert!(!store.paths.worktrees.join(&reserved.run.run_id).exists());
        assert!(branches(&store).trim().is_empty());
        let record = newest_record(&store).expect("record");
        assert_eq!(record.outcome, ReflectionOutcome::Merged);
        assert_eq!(record.run_id, reserved.run.run_id);
        assert!(
            reservations(&store, &config)
                .read_state()
                .expect("state")
                .active
                .is_none()
        );
        assert_eq!(
            read_journal_state(&store, "s1")
                .reflected_through_message_id
                .as_deref(),
            Some("a1")
        );
    }

    #[test]
    fn a_file_without_a_description_fails_and_leaves_the_repo_alone() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let config = EngineConfig::default();
        let head = store.head();
        request_reflection(&store, &config, "s1", &entries(), None).expect("reserve");
        let child = Writes(vec![("notes/bad.md", "no frontmatter\n")]);
        let reports = run_lane(&store, &config, &child).expect("run");
        assert_eq!(reports[0].outcome, ReflectionOutcome::Failed);
        assert_eq!(store.head(), head);
        assert!(!store.paths.repo.join("notes/bad.md").exists());
        assert!(branches(&store).trim().is_empty());
        assert_eq!(
            read_journal_state(&store, "s1").reflected_through_message_id,
            None
        );
    }

    #[test]
    fn a_child_that_changes_nothing_reports_no_changes() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let config = EngineConfig::default();
        request_reflection(&store, &config, "s1", &entries(), None).expect("reserve");
        let reports = run_lane(&store, &config, &Writes(Vec::new())).expect("run");
        assert_eq!(reports[0].outcome, ReflectionOutcome::NoChanges);
    }

    #[test]
    fn enough_settled_steps_reserve_a_step_count_run() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let view = serde_json::json!({"memory": {"reflection": {"trigger": {"step_count": 1}}}});
        let config = EngineConfig::for_identity(&view, &store.identity);
        let reserved = on_settled(&store, &config, "s1", &entries(), None)
            .expect("settle")
            .expect("reserved");
        assert_eq!(reserved.run.request.trigger, ReflectionTrigger::StepCount);
        let second = on_settled(&store, &config, "s1", &entries(), None).expect("settle");
        assert!(second.is_none());
    }

    struct Probe {
        alive: bool,
    }

    impl crate::stale_holder::ReflectionLockProbe for Probe {
        fn read_text(&self, path: &Path) -> Result<String, crate::stale_holder::LockReadError> {
            std::fs::read_to_string(path)
                .map_err(|_| crate::stale_holder::LockReadError::new("ENOENT"))
        }
        fn hostname(&self) -> String {
            crate::host_identity::hostname()
        }
        fn pid_liveness(&self, _pid: u32) -> crate::stale_holder::ProcessLiveness {
            if self.alive {
                crate::stale_holder::ProcessLiveness::Alive
            } else {
                crate::stale_holder::ProcessLiveness::Dead
            }
        }
        fn process_start_identity(&self, _pid: u32) -> Result<Option<String>, String> {
            Ok(None)
        }
    }

    fn orphan(store: &MemoryStore, config: &EngineConfig) -> String {
        let reserved = request_reflection(store, config, "s1", &entries(), None).expect("reserve");
        let run_id = reserved.run.run_id;
        let path = store
            .paths
            .worktrees
            .join(&run_id)
            .to_string_lossy()
            .into_owned();
        let branch = format!("{BRANCH_PREFIX}{run_id}");
        store
            .git_ok(
                &store.paths.repo,
                &["worktree", "add", "-q", "-b", &branch, &path, "HEAD"],
            )
            .expect("leftover worktree");
        run_id
    }

    #[test]
    fn a_run_left_by_a_dead_launcher_is_cleaned_and_rerun() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let config = EngineConfig::default();
        let run_id = orphan(&store, &config);
        let child = Writes(vec![(
            "notes/testing.md",
            "---\ndescription: testing habits\n---\nRun the tests first.\n",
        )]);
        let reports = run_lane_with(&store, &config, &child, &Probe { alive: false }).expect("run");
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].run_id, run_id);
        assert_eq!(reports[0].outcome, ReflectionOutcome::Merged);
        assert!(!store.paths.worktrees.join(&run_id).exists());
        assert!(branches(&store).trim().is_empty());
        assert!(
            reservations(&store, &config)
                .read_state()
                .expect("state")
                .active
                .is_none()
        );
        assert_eq!(newest_record(&store).expect("record").run_id, run_id);
    }

    #[test]
    fn a_run_held_by_a_live_launcher_is_left_alone() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let config = EngineConfig::default();
        let run_id = orphan(&store, &config);
        let reports = run_lane_with(&store, &config, &Writes(Vec::new()), &Probe { alive: true })
            .expect("run");
        assert!(reports.is_empty());
        assert!(store.paths.worktrees.join(&run_id).exists());
        assert_eq!(
            reservations(&store, &config)
                .read_state()
                .expect("state")
                .active
                .map(|run| run.run_id),
            Some(run_id)
        );
    }

    #[test]
    fn no_active_reservation_means_nothing_to_run() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let reports = run_lane(&store, &EngineConfig::default(), &Writes(Vec::new())).expect("run");
        assert!(reports.is_empty());
    }

    struct Recording {
        writes: Vec<(&'static str, &'static str)>,
        wrappers: std::sync::Mutex<Vec<Vec<String>>>,
    }

    impl Recording {
        fn new(writes: Vec<(&'static str, &'static str)>) -> Self {
            Self {
                writes,
                wrappers: std::sync::Mutex::default(),
            }
        }

        fn launches(&self) -> Vec<Vec<String>> {
            self.wrappers.lock().expect("wrappers").clone()
        }
    }

    impl ReflectionChild for Recording {
        fn run(&self, launch: &ChildLaunch) -> ChildExit {
            self.wrappers
                .lock()
                .expect("wrappers")
                .push(launch.wrapper.clone());
            Writes(self.writes.clone()).run(launch)
        }
    }

    struct FakeHost(bool);

    impl crate::sandbox::SandboxHost for FakeHost {
        fn os(&self) -> &str {
            "linux"
        }

        fn which(&self, program: &str) -> Option<PathBuf> {
            (self.0 && program == "bwrap").then(|| PathBuf::from("/usr/bin/bwrap"))
        }

        fn runs(&self, _argv: &[String]) -> bool {
            self.0
        }
    }

    fn sandbox_config(mode: &str) -> EngineConfig {
        let view = serde_json::json!({"memory": {"reflection": {"sandbox": mode}}});
        EngineConfig::for_identity(&view, "proj-12345678")
    }

    fn run_with(
        store: &MemoryStore,
        config: &EngineConfig,
        child: &dyn ReflectionChild,
        bwrap: bool,
    ) -> Vec<RunReport> {
        run_lane_in(
            store,
            config,
            child,
            &crate::stale_holder::SystemReflectionLockProbe,
            &FakeHost(bwrap),
        )
        .expect("run")
    }

    #[test]
    fn sandbox_off_starts_the_child_without_a_wrapper() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let config = sandbox_config("off");
        request_reflection(&store, &config, "s1", &entries(), None).expect("reserve");
        let child = Recording::new(Vec::new());
        run_with(&store, &config, &child, true);
        assert_eq!(child.launches(), vec![Vec::<String>::new()]);
        assert!(!newest_record(&store).expect("record").sandboxed);
    }

    #[test]
    fn sandbox_required_wraps_the_child_in_bwrap() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let config = sandbox_config("required");
        request_reflection(&store, &config, "s1", &entries(), None).expect("reserve");
        let child = Recording::new(Vec::new());
        run_with(&store, &config, &child, true);
        let launches = child.launches();
        assert_eq!(launches.len(), 1);
        assert_eq!(
            launches[0].first().map(String::as_str),
            Some("/usr/bin/bwrap")
        );
        assert!(newest_record(&store).expect("record").sandboxed);
    }

    #[test]
    fn sandbox_required_without_bwrap_fails_without_starting_the_child() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let config = sandbox_config("required");
        request_reflection(&store, &config, "s1", &entries(), None).expect("reserve");
        let child = Recording::new(Vec::new());
        let reports = run_with(&store, &config, &child, false);
        assert_eq!(reports[0].outcome, ReflectionOutcome::Failed);
        assert!(child.launches().is_empty());
        let record = newest_record(&store).expect("record");
        assert!(
            record
                .detail
                .as_deref()
                .is_some_and(|detail| detail.starts_with(crate::sandbox::UNAVAILABLE_REASON)),
            "{record:?}"
        );
    }

    #[test]
    fn sandbox_auto_without_bwrap_runs_the_child_and_records_a_warning() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let config = sandbox_config("auto");
        request_reflection(&store, &config, "s1", &entries(), None).expect("reserve");
        let child = Recording::new(Vec::new());
        let reports = run_with(&store, &config, &child, false);
        assert_eq!(reports[0].outcome, ReflectionOutcome::NoChanges);
        assert_eq!(child.launches().len(), 1);
        let record = newest_record(&store).expect("record");
        assert!(!record.sandboxed);
        assert!(
            record
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("without a sandbox")),
            "{record:?}"
        );
    }

    #[test]
    fn integration_merge_leaves_the_run_branch_for_a_manual_merge() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let view = serde_json::json!({"memory": {"reflection": {"merge": "integration", "sandbox": "off"}}});
        let config = EngineConfig::for_identity(&view, &store.identity);
        let head = store.head();
        let reserved =
            request_reflection(&store, &config, "s1", &entries(), None).expect("reserve");
        let child = Writes(vec![(
            "notes/testing.md",
            "---\ndescription: testing habits\n---\nRun the tests first.\n",
        )]);
        let reports = run_lane(&store, &config, &child).expect("run");
        assert_eq!(reports[0].outcome, ReflectionOutcome::AwaitingMerge);
        assert_eq!(store.head(), head);
        let branch = run_branch(&reserved.run.run_id);
        assert!(branches(&store).contains(&branch));
        assert!(!store.paths.worktrees.join(&reserved.run.run_id).exists());
        let record = newest_record(&store).expect("record");
        assert_eq!(record.outcome, ReflectionOutcome::AwaitingMerge);
        assert!(
            record
                .render()
                .expect("render")
                .contains("\"awaiting_merge\"")
        );
        assert!(
            record
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains(&format!("git merge {branch}")))
        );
    }

    #[test]
    fn a_full_reflection_slot_leaves_the_reservation_active() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let config = EngineConfig::default();
        let reserved =
            request_reflection(&store, &config, "s1", &entries(), None).expect("reserve");
        let _held = crate::engine::take_slot(&reflection_slots_dir(&store), 1, "test-holder")
            .expect("slot");
        let child = Recording::new(Vec::new());
        let reports = run_lane(&store, &config, &child).expect("run");
        assert!(reports.is_empty());
        assert!(child.launches().is_empty());
        assert_eq!(
            reservations(&store, &config)
                .read_state()
                .expect("state")
                .active
                .map(|run| run.run_id),
            Some(reserved.run.run_id)
        );
    }
}
