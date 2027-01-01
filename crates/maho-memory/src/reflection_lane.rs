//! The reflection lane: a child agent revises memory in a git worktree, and the result is merged
//! back when it validates.
//!
//! Behaviour spec: `docs/cleanroom/specs/memory-engine.md` §8. When to reserve a run is
//! [`crate::reflection_machine`]; the persisted reservation is
//! [`crate::reflection_reservation::ReservationStore`]; the per-conversation progress is
//! [`crate::cursor`]. This module captures snapshots, runs a reserved run end to end, and backs
//! `mhc memory run-lane`.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{MAIN_SEPARATOR, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use maho_ext_api::ChildPermissions;
use serde_json::Value;

use crate::cursor::{
    ReflectionTranscriptState, SessionFileStamp, TranscriptEntry,
    capture_cursor_snapshot_with_max_bytes, count_completed_steps, derive_state,
    initial_reflection_state, parse_state,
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
/// Most conversation text one run reads, in characters.
///
/// A run that reads more than it can work through before `memory.reflection.timeout_minutes` loses
/// everything it did, and the next run starts from an even larger backlog: runs handed 150,000
/// characters were still editing when the 25-minute deadline killed them, run after run. A larger
/// backlog is read over several runs instead ([`fit_to_budget`]).
pub const MAX_PAYLOAD_CHARS: usize = 60_000;
const BRANCH_PREFIX: &str = "memory-run/";
const SCHEDULER_WAIT: Duration = Duration::from_secs(5);
/// The only tools a reflection or dream child gets (omo #16172): it inspects the conversations and
/// the memory tree (read/grep/find/ls) and edits or creates files (edit/write, or apply_patch, which
/// the GPT apply-patch extension puts in their place for an OpenAI GPT model; without it on the list
/// such a child is left with no tool that writes). There is no shell, so it can run no git, CLI or
/// script; the lane commits its edits.
pub const REFLECTION_CHILD_TOOLS: &str = "read,grep,find,ls,edit,write,apply_patch";
/// The thinking level of a reflection or dream child unless `memory.reflection.thinking` names one:
/// it summarises conversations into notes, and the session's own level (often `max`) multiplied the
/// cost of every run.
const DEFAULT_CHILD_THINKING: &str = "low";
/// The discovery a reflection or dream child switches off: it works from the files it is given, so
/// the person's skills, prompt templates and context files (`AGENTS.md`) have no place in it
/// (oh-my-openagent `spawn-payload.ts`). User extensions go too, unless its model needs one
/// ([`needs_extensions`]).
const REFLECTION_CHILD_DISCOVERY_OFF: [&str; 3] =
    ["--no-skills", "--no-prompt-templates", "--no-context-files"];
/// Credentials that let a process act on the person's repositories or code-hosting account. A
/// reflection or dream child edits only its worktree and the lane commits for it (omo #16172), so
/// none of these, nor any `GIT_*` variable, reaches it. Model provider keys stay: the child needs
/// them to run its model.
const REPOSITORY_CREDENTIAL_NAMES: [&str; 7] = [
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "GITHUB_ENTERPRISE_TOKEN",
    "GITLAB_TOKEN",
    "SSH_AUTH_SOCK",
    "SSH_ASKPASS",
];

/// What a manual `/reflect` or `/dream` was asked for, beyond the default (`memory-surface.md` §4):
/// the conversations it covers, its focus and the document a dream writes into. At most one of
/// `recent`, `conversations` and `transcript` is set.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunSelection {
    /// What the run should pay particular attention to.
    pub focus: Option<String>,
    /// This conversation plus the newest others that still have unreflected text.
    pub recent: Option<usize>,
    /// Exactly these conversations.
    pub conversations: Option<Vec<String>>,
    /// A session file imported as the only conversation of a dream.
    pub transcript: Option<PathBuf>,
    /// The repository document a dream writes its findings into.
    pub target_doc: Option<String>,
}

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
    /// `--permission` rules appended after the session's own, so they win on a match (the last
    /// matching rule decides).
    pub extra_rules: Option<String>,
    /// Start the child without the repository credentials it would inherit
    /// (`repository_credentials`).
    pub without_repository_credentials: bool,
}

/// The environment variables to remove from a child that must not act on repositories: every name
/// of [`REPOSITORY_CREDENTIAL_NAMES`], whether inherited or not, and every inherited name that is
/// one of them in another case or starts with `GIT_`.
fn repository_credentials(
    inherited: impl IntoIterator<Item = std::ffi::OsString>,
) -> Vec<std::ffi::OsString> {
    let mut names: Vec<std::ffi::OsString> = REPOSITORY_CREDENTIAL_NAMES
        .iter()
        .map(std::ffi::OsString::from)
        .collect();
    names.extend(inherited.into_iter().filter(|name| {
        let upper = name.to_string_lossy().to_uppercase();
        upper.starts_with("GIT_") || REPOSITORY_CREDENTIAL_NAMES.contains(&upper.as_str())
    }));
    names
}

/// Starts the reflection child; tests substitute one that edits the worktree directly.
pub trait ReflectionChild: Send + Sync {
    fn run(&self, launch: &ChildLaunch) -> ChildExit;
}

/// The real child: an `mhc` executable in print mode.
pub struct ProcessChild {
    pub executable: PathBuf,
    /// The permission mode and tool exclusions of the session that started the lane, which every
    /// child keeps; only a launch's `extra_rules` add to it.
    pub permissions: ChildPermissions,
}

impl ProcessChild {
    /// The child's command line: the sandbox prefix, this executable, the session's permission
    /// flags with the launch's extra rules after the session's rules, then the launch's own
    /// arguments. The extra rules may lift a deny of the session, which only rules in one
    /// `--permission` value can do.
    fn command(&self, launch: &ChildLaunch) -> Command {
        let mut permissions = self.permissions.clone();
        if let Some(extra) = &launch.extra_rules {
            permissions.rules = Some(match permissions.rules.as_deref() {
                Some(rules) if !rules.trim().is_empty() => format!("{rules},{extra}"),
                _ => extra.clone(),
            });
        }
        let mut command = match launch.wrapper.split_first() {
            Some((program, prefix)) => {
                let mut command = Command::new(program);
                command.args(prefix).arg(&self.executable);
                command
            }
            None => Command::new(&self.executable),
        };
        // The child works in its worktree, not in the repository mhc was started for.
        maho_support::clear_repository_env(&mut command);
        command.args(permissions.args()).args(&launch.args);
        if launch.without_repository_credentials {
            for name in repository_credentials(std::env::vars_os().map(|(name, _)| name)) {
                command.env_remove(name);
            }
        }
        command
    }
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
        let mut command = self.command(launch);
        command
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

/// The part of `entry` that [`transcript_entries`] and the facts lane read, its user or assistant
/// text, as an entry that gives the same turn; `None` when it has none.
pub(crate) fn conversation_entry(entry: &Value) -> Option<Value> {
    let turn = transcript_entries(std::slice::from_ref(entry)).pop()?;
    Some(serde_json::json!({
        "type": "message",
        "id": turn.source_message_id,
        "timestamp": turn.captured_at,
        "message": {"role": turn.kind, "content": turn.text},
    }))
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
    let now = jiff::Timestamp::now().as_millisecond();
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

fn dream_max_chars(config: &EngineConfig) -> usize {
    usize::try_from(config.number("/dream/auto_select_max_chars", 150_000)).unwrap_or(150_000)
}

/// Other conversations of this identity, newest first, within the dream's size limits.
fn dream_conversations(
    store: &MemoryStore,
    config: &EngineConfig,
    sessions_dir: Option<&Path>,
    current: &str,
) -> Vec<CapturedConversation> {
    let max = usize::try_from(config.number("/dream/auto_select_max", 5)).unwrap_or(5);
    newest_unreflected(
        store,
        sessions_dir,
        current,
        max.saturating_sub(1),
        dream_max_chars(config),
    )
}

#[cfg(test)]
std::thread_local! {
    static NEWEST_UNREFLECTED_SESSION_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static NEWEST_RECORD_FILE_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct CleanSessionIndexEntry {
    conversation_id: String,
    session: SessionFileStamp,
    journal: SessionFileStamp,
}

fn clean_sessions_index_path(store: &MemoryStore) -> PathBuf {
    store.paths.reflection.join("clean-sessions.json")
}

fn read_clean_sessions_index(store: &MemoryStore) -> BTreeMap<String, CleanSessionIndexEntry> {
    std::fs::read_to_string(clean_sessions_index_path(store))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn write_clean_sessions_index(
    store: &MemoryStore,
    index: &BTreeMap<String, CleanSessionIndexEntry>,
) {
    let path = clean_sessions_index_path(store);
    let written = serde_json::to_vec(index)
        .map_err(|error| error.to_string())
        .and_then(|bytes| write_atomic(&path, &bytes));
    if let Err(error) = written {
        crate::engine::warn(&format!("memory reflection clean index: {error}"));
    }
}

fn candidate_session_ids(path: &Path) -> [Option<&str>; 2] {
    let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
        return [None, None];
    };
    match stem.split_once('_') {
        Some((_, id)) if !id.is_empty() => [Some(id), Some(stem)],
        _ => [Some(stem), None],
    }
}

fn is_fully_reflected(state: &ReflectionTranscriptState) -> bool {
    state.reflected_through_message_id.is_some()
        && state.unreflected_bytes == Some(0)
        && state.steps_since_last_successful_reflection == 0
}

fn file_stamp(path: &Path) -> Option<SessionFileStamp> {
    std::fs::metadata(path)
        .ok()
        .and_then(|meta| SessionFileStamp::from_metadata(&meta))
}

/// Up to `limit` conversations other than `current` that still have unreflected text, newest
/// first, whose text fits `max_chars` together.
///
/// Sessions whose recorded length and modification time match both the session file and its
/// reflection journal (with zero unreflected bytes) are skipped without reading the `.jsonl` file.
/// Whenever metadata is missing, mismatched, or unsure, the session file is read in full.
fn newest_unreflected(
    store: &MemoryStore,
    sessions_dir: Option<&Path>,
    current: &str,
    limit: usize,
    max_chars: usize,
) -> Vec<CapturedConversation> {
    let Some(dir) = sessions_dir else {
        return Vec::new();
    };
    let Ok(listing) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<(std::time::SystemTime, std::fs::Metadata, PathBuf)> = listing
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .filter_map(|path| {
            let meta = std::fs::metadata(&path).ok()?;
            let modified = meta.modified().ok()?;
            Some((modified, meta, path))
        })
        .collect();
    files.sort_by_key(|(modified, _, _)| std::cmp::Reverse(*modified));
    let mut clean_index = read_clean_sessions_index(store);
    let mut index_dirty = false;
    let present_names: BTreeSet<String> = files
        .iter()
        .filter_map(|(_, _, path)| {
            path.file_name()
                .and_then(|name| name.to_str())
                .map(str::to_owned)
        })
        .collect();
    let before_prune = clean_index.len();
    clean_index.retain(|name, _| present_names.contains(name));
    if clean_index.len() != before_prune {
        index_dirty = true;
    }

    let mut out = Vec::new();
    let mut used = 0usize;
    for (_, meta, path) in files {
        if out.len() >= limit {
            break;
        }
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned);
        let session_stamp = SessionFileStamp::from_metadata(&meta);

        // Fast path 1: verified clean-index entry matching both session and journal (len, mtime).
        if let (Some(name), Some(s_stamp)) = (file_name.as_deref(), session_stamp)
            && let Some(entry) = clean_index.get(name)
            && entry.conversation_id != current
            && entry.session == s_stamp
            && file_stamp(&journal_path(store, &entry.conversation_id)) == Some(entry.journal)
        {
            continue;
        }

        // Fast path 2: per-session journal carries matching session (len, mtime) and 0 unreflected.
        if let Some(s_stamp) = session_stamp {
            let mut matched_clean = false;
            for cand_id in candidate_session_ids(&path).into_iter().flatten() {
                if cand_id == current {
                    continue;
                }
                let jpath = journal_path(store, cand_id);
                let Some(j_stamp) = file_stamp(&jpath) else {
                    continue;
                };
                let Some(stored) = std::fs::read_to_string(&jpath)
                    .ok()
                    .and_then(|text| parse_state(&text).ok())
                else {
                    continue;
                };
                if is_fully_reflected(&stored) && stored.session_file_stamp == Some(s_stamp) {
                    if let Some(name) = file_name.clone() {
                        clean_index.insert(
                            name,
                            CleanSessionIndexEntry {
                                conversation_id: cand_id.to_owned(),
                                session: s_stamp,
                                journal: j_stamp,
                            },
                        );
                        index_dirty = true;
                    }
                    matched_clean = true;
                    break;
                }
            }
            if matched_clean {
                continue;
            }
        }

        #[cfg(test)]
        NEWEST_UNREFLECTED_SESSION_READS.with(|reads| reads.set(reads.get() + 1));
        let Some((id, entries)) = read_session_file(&path) else {
            continue;
        };
        if id == current {
            continue;
        }
        let transcript = transcript_entries(&entries);
        let stored = read_journal_state(store, &id);
        let mut state = derive_state(&stored, &transcript);
        let Some(snapshot) =
            capture_cursor_snapshot_with_max_bytes(&transcript, &state, Some(SNAPSHOT_MAX_BYTES))
        else {
            // Confirm file did not change while we read it before recording its stamp.
            if is_fully_reflected(&state)
                && let Some(s_stamp) = session_stamp
                && file_stamp(&path) == Some(s_stamp)
            {
                state.session_file_stamp = Some(s_stamp);
                if stored.session_file_stamp != Some(s_stamp) || stored.unreflected_bytes != Some(0)
                {
                    write_journal_state(store, &id, &state);
                }
                if let (Some(name), Some(j_stamp)) =
                    (file_name, file_stamp(&journal_path(store, &id)))
                {
                    clean_index.insert(
                        name,
                        CleanSessionIndexEntry {
                            conversation_id: id,
                            session: s_stamp,
                            journal: j_stamp,
                        },
                    );
                    index_dirty = true;
                }
            }
            continue;
        };
        if let Some(name) = file_name.as_deref()
            && clean_index.remove(name).is_some()
        {
            index_dirty = true;
        }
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
    if index_dirty {
        write_clean_sessions_index(store, &clean_index);
    }
    out
}

#[cfg(test)]
fn newest_unreflected_full_scan(
    store: &MemoryStore,
    sessions_dir: Option<&Path>,
    current: &str,
    limit: usize,
    max_chars: usize,
) -> Vec<CapturedConversation> {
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
        if out.len() >= limit {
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

fn capture(
    store: &MemoryStore,
    conversation_id: &str,
    entries: &[Value],
) -> Option<CapturedConversation> {
    let transcript = transcript_entries(entries);
    let state = derive_state(&read_journal_state(store, conversation_id), &transcript);
    capture_cursor_snapshot_with_max_bytes(&transcript, &state, Some(SNAPSHOT_MAX_BYTES)).map(
        |snapshot| CapturedConversation {
            conversation_id: conversation_id.to_owned(),
            snapshot,
        },
    )
}

/// Snapshots of the named conversations; the current one comes from its journal, the others from
/// their session files. Naming a conversation without a session file is an error.
fn capture_named(
    store: &MemoryStore,
    sessions_dir: Option<&Path>,
    ids: &[String],
    current: &JournalSnapshot,
) -> Result<Vec<CapturedConversation>, String> {
    let mut found: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    if let Some(listing) = sessions_dir.and_then(|dir| std::fs::read_dir(dir).ok()) {
        for path in listing.flatten().map(|entry| entry.path()) {
            if path.extension().is_none_or(|ext| ext != "jsonl") {
                continue;
            }
            if let Some((id, entries)) = read_session_file(&path)
                && ids.contains(&id)
                && id != current.conversation_id
            {
                found.insert(id, entries);
            }
        }
    }
    let missing: Vec<&str> = ids
        .iter()
        .filter(|id| **id != current.conversation_id && !found.contains_key(*id))
        .map(String::as_str)
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "no session file found for conversation {}",
            missing.join(", ")
        ));
    }
    Ok(ids
        .iter()
        .filter_map(|id| {
            if *id == current.conversation_id {
                current
                    .snapshot
                    .clone()
                    .map(|snapshot| CapturedConversation {
                        conversation_id: id.clone(),
                        snapshot,
                    })
            } else {
                capture(store, id, found.get(id)?)
            }
        })
        .collect())
}

/// Copy a session file into the identity's transcript staging directory under a fresh
/// conversation id and capture it whole.
fn import_transcript(store: &MemoryStore, path: &Path) -> Result<CapturedConversation, String> {
    if !path.is_file() {
        return Err(format!("no session file at {}", path.display()));
    }
    let (_, entries) = read_session_file(path)
        .ok_or_else(|| format!("{} is not a session file", path.display()))?;
    let id = crate::random_ids::random_id();
    std::fs::create_dir_all(&store.paths.transcripts)
        .map_err(|error| format!("{}: {error}", store.paths.transcripts.display()))?;
    let staged = store.paths.transcripts.join(format!("{id}.jsonl"));
    std::fs::copy(path, &staged).map_err(|error| format!("{}: {error}", staged.display()))?;
    capture(store, &id, &entries)
        .ok_or_else(|| format!("{} has no conversation text", path.display()))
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

/// Record what a lane child, which has no model registry of its own, chooses its model from: the
/// session's model (the last fallback) and `available`, the `provider/id` of every model the
/// session has credentials for.
pub fn remember_session_model(store: &MemoryStore, model: Option<&str>, available: &[String]) {
    let Some(model) = model else { return };
    let path = store.paths.reflection.join("lane.json");
    let written = write_atomic(
        &path,
        serde_json::json!({ "model": model, "available": available })
            .to_string()
            .as_bytes(),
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
    if crate::cursor::backing_off(&snapshot.state, jiff::Timestamp::now().as_millisecond()) {
        return Ok(None);
    }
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

/// `/reflect [--recent N | --conversation <ids>] [focus]`: a manual run for the current
/// conversation, or for the conversations `selection` names.
pub fn request_reflection(
    store: &MemoryStore,
    config: &EngineConfig,
    session: &str,
    entries: &[Value],
    sessions_dir: Option<&Path>,
    selection: &RunSelection,
) -> Result<ReservationResult, String> {
    let current = journal(store, session, entries);
    let evaluated = crate::reflection_machine::evaluate_transitions(
        MachineState {
            journal: current.clone(),
            reservation: Default::default(),
            config: trigger_config(config),
        },
        ReflectionEvent::Manual {
            focus: selection.focus.clone(),
            recent_n: selection.recent,
            conversation_ids: selection.conversations.clone(),
        },
    );
    let EvaluationAction::Reserve(mut request) = evaluated.action else {
        return Err("nothing to reflect on".to_owned());
    };
    if let Some(ids) = &selection.conversations {
        request.snapshots = capture_named(store, sessions_dir, ids, &current)?;
    } else if let Some(recent) = selection.recent {
        for captured in newest_unreflected(
            store,
            sessions_dir,
            session,
            recent.saturating_sub(1),
            usize::MAX,
        ) {
            request
                .conversation_ids
                .push(captured.conversation_id.clone());
            request.snapshots.push(captured);
        }
    }
    reserve(store, config, request)
}

/// A dream over this and other recent conversations; `None` when an automatic dream is too soon.
pub fn request_dream(
    store: &MemoryStore,
    config: &EngineConfig,
    session: &str,
    entries: &[Value],
    sessions_dir: Option<&Path>,
    origin: DreamOrigin,
    selection: &RunSelection,
) -> Result<Option<ReservationResult>, String> {
    if origin.is_automatic() && dream_too_recent(store, config) {
        return Ok(None);
    }
    let mut request = ReflectionRequest {
        trigger: ReflectionTrigger::Dream,
        origin: Some(origin),
        conversation_ids: Vec::new(),
        snapshots: Vec::new(),
        focus: selection.focus.clone(),
        recent_n: selection.recent,
        target_doc: selection.target_doc.clone(),
    };
    if let Some(path) = &selection.transcript {
        ensure_dream_policy(store, config);
        let captured = import_transcript(store, path)?;
        request
            .conversation_ids
            .push(captured.conversation_id.clone());
        request.snapshots.push(captured);
    } else if let Some(ids) = &selection.conversations {
        ensure_dream_policy(store, config);
        let current = journal(store, session, entries);
        request.snapshots = capture_named(store, sessions_dir, ids, &current)?;
        request.conversation_ids = ids.clone();
    } else {
        let current = journal(store, session, entries);
        request.conversation_ids.push(session.to_owned());
        if let Some(snapshot) = current.snapshot {
            request.snapshots.push(CapturedConversation {
                conversation_id: session.to_owned(),
                snapshot,
            });
        }
        match selection.recent {
            Some(recent) => {
                ensure_dream_policy(store, config);
                for captured in newest_unreflected(
                    store,
                    sessions_dir,
                    session,
                    recent.saturating_sub(1),
                    dream_max_chars(config),
                ) {
                    request
                        .conversation_ids
                        .push(captured.conversation_id.clone());
                    request.snapshots.push(captured);
                }
                if request.snapshots.is_empty() {
                    return Err("no conversation has new text to dream over".to_owned());
                }
            }
            None => widen_dream(store, config, &mut request, sessions_dir, session),
        }
    }
    if origin.is_automatic() && request.snapshots.is_empty() {
        return Ok(None);
    }
    reserve(store, config, request).map(Some)
}

/// The characters one transcript entry contributes to `conversations.md`.
fn entry_chars(entry: &TranscriptEntry) -> usize {
    entry
        .text
        .as_ref()
        .map_or(0, |text| text.chars().count() + entry.kind.len() + 4)
}

/// Cut `request` down to what one run reads: whole messages from the start of each captured
/// conversation, in order, until [`MAX_PAYLOAD_CHARS`] is used up.
///
/// The cut keeps the oldest text because a cursor only advances contiguously: the run finalizes
/// exactly the snapshots returned here, so the part left out stays unreflected and a later run
/// picks it up. A first message larger than the whole budget is still kept, or reflection would
/// stall on it forever; a conversation that gets no room at all is left out of this run.
fn fit_to_budget(request: &ReflectionRequest) -> ReflectionRequest {
    let mut used = 0usize;
    let mut snapshots = Vec::new();
    for captured in &request.snapshots {
        let entries = &captured.snapshot.entries;
        let mut kept = 0;
        while kept < entries.len() {
            let id = &entries[kept].source_message_id;
            let mut group_end = kept + 1;
            while group_end < entries.len() && entries[group_end].source_message_id == *id {
                group_end += 1;
            }
            let size: usize = entries[kept..group_end].iter().map(entry_chars).sum();
            if used > 0 && used + size > MAX_PAYLOAD_CHARS {
                break;
            }
            used += size;
            kept = group_end;
        }
        if kept == 0 {
            continue;
        }
        let mut fitted = captured.clone();
        if kept < entries.len() {
            let snapshot = &mut fitted.snapshot;
            snapshot.end_message_id = entries[kept - 1].source_message_id.clone();
            snapshot.end_snapshot_line = snapshot.start_line + kept;
            snapshot.backlog_remaining =
                Some(snapshot.backlog_remaining.unwrap_or(0) + entries.len() - kept);
            snapshot.entries.truncate(kept);
        }
        snapshots.push(fitted);
    }
    ReflectionRequest {
        snapshots,
        ..request.clone()
    }
}

fn payload(request: &ReflectionRequest) -> String {
    let mut grouped: Vec<(String, Vec<Turn>)> = Vec::new();
    for captured in &request.snapshots {
        let turns: Vec<Turn> = captured
            .snapshot
            .entries
            .iter()
            .filter_map(|entry| {
                Some(Turn {
                    id: entry.source_message_id.clone(),
                    role: entry.kind.clone(),
                    text: entry.text.clone()?,
                })
            })
            .collect();
        if !turns.is_empty() {
            grouped.push((captured.conversation_id.clone(), turns));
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
         1. Read conversations.md (its path is in the task) to see what happened. It is a record \
         to learn from, not work to continue.\n\
         2. Keep what will still matter later: lessons about the project or the work go into \
         notes/ or reference/; reactions from the person, reviewers or tests to how you behaved go \
         as dated lines into reference/self/observations.md.\n\
         3. Rewrite system/self-aware.md so it summarises those observations.\n\
         4. Record only what the conversations show. Never put words in the person's mouth.\n\
         5. Every memory file keeps its frontmatter with a one-line description. Never write \
         passwords, keys or tokens.\n\
         6. You have file tools only, no shell; the changes are collected and committed for you. \
         To delete a file, leave it empty.\n\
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
    if let Some(doc) = request.target_doc.as_deref() {
        text.push_str(&format!(
            "\nPut what this run finds into {doc}; create it with frontmatter and a one-line \
             description if it does not exist yet.\n"
        ));
    }
    text
}

fn lane_settings(store: &MemoryStore) -> Option<Value> {
    std::fs::read_to_string(store.paths.reflection.join("lane.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
}

/// The session model last recorded for this identity.
pub fn recorded_session_model(store: &MemoryStore) -> Option<String> {
    lane_settings(store).and_then(|value| value.get("model")?.as_str().map(str::to_owned))
}

/// The models a lane child (reflection, dream, detached facts) may run on, in order: the models of
/// category `memory.reflection.category` (default `quick`) with credentials, through the same
/// candidates as the advisor (configured models first, then the built-in lane). The recorded
/// session model stands in only when there is none, so a refused small model never moves the run
/// onto the session's larger one. Credentials are those the session recorded; without that record only a model the person
/// configured for the category is trusted, since a built-in lane model may have no login here.
pub fn child_models(store: &MemoryStore, config: &EngineConfig) -> Vec<String> {
    let category = config
        .text("/reflection/category")
        .unwrap_or_else(|| "quick".to_owned());
    let available: Option<Vec<String>> = lane_settings(store).and_then(|value| {
        value.get("available")?.as_array().map(|models| {
            models
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
    });
    let mut models: Vec<String> = match available {
        Some(available) => config
            .category_candidates(&category)
            .into_iter()
            .filter(|candidate| maho_task::models::is_available(&available, candidate))
            .collect(),
        None => config.category_model(&category).into_iter().collect(),
    };
    if models.is_empty() {
        models.extend(recorded_session_model(store));
    }
    models
}

/// The model a lane child starts on: the first of [`child_models`].
pub fn child_model(store: &MemoryStore, config: &EngineConfig) -> Option<String> {
    child_models(store, config).into_iter().next()
}

/// The error a failed child ended with: the last line it wrote to `log`.
pub(crate) fn child_error(log: &Path) -> Option<String> {
    let text = std::fs::read(log).ok()?;
    String::from_utf8_lossy(&text)
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_owned)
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

/// Run ids that left a worktree under `runtime/worktrees` although no reservation owns them.
pub fn orphan_runs(store: &MemoryStore) -> Result<Vec<String>, String> {
    let state = crate::reflection_reservation::read_state(&ReservationPaths::under(
        &store.paths.reflection,
    ))
    .map_err(|error| error.to_string())?;
    let owned: BTreeSet<String> = state
        .active
        .into_iter()
        .chain(state.pending)
        .map(|run| run.run_id)
        .collect();
    let Ok(listing) = std::fs::read_dir(&store.paths.worktrees) else {
        return Ok(Vec::new());
    };
    let mut leftovers: Vec<String> = listing
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|run_id| !owned.contains(run_id))
        .collect();
    leftovers.sort();
    Ok(leftovers)
}

/// The run branches `memory.reflection.merge: integration` leaves for a manual merge: `memory-run/*`
/// branches HEAD does not contain yet.
pub fn unmerged_run_branches(store: &MemoryStore) -> Result<Vec<String>, String> {
    if store.head().is_none() {
        return Ok(Vec::new());
    }
    let pattern = format!("{BRANCH_PREFIX}*");
    let listing = store.git_ok(
        &store.paths.repo,
        &[
            "branch",
            "--no-merged",
            "HEAD",
            "--list",
            &pattern,
            "--format=%(refname:short)",
        ],
    )?;
    let mut branches: Vec<String> = listing
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    branches.sort();
    Ok(branches)
}

/// Remove the worktree and branch of every run [`orphan_runs`] names, holding the scheduler lock so
/// no reservation can appear meanwhile; returns the run ids removed. A run no reservation owns has
/// no launcher either (the active reservation records it), so none is still executing one of them.
pub fn remove_orphan_runs(store: &MemoryStore) -> Result<Vec<String>, String> {
    let _guard = scheduler_lock(store)?;
    let orphans = orphan_runs(store)?;
    for run_id in &orphans {
        remove_worktree(
            store,
            &store.paths.worktrees.join(run_id),
            &format!("{BRANCH_PREFIX}{run_id}"),
        );
    }
    Ok(orphans)
}

/// The memory homes a reflection child edits: the directories [`crate::engine::is_content_path`]
/// accepts, so a change anywhere else fails the run anyway. Neither the worktree root nor its
/// `.git` link is among them.
pub(crate) const MEMORY_HOMES: [&str; 6] = [
    "system",
    "notes",
    "people",
    "project",
    "reference",
    "skills",
];

/// `text` as a `--permission` pattern, when a rule can carry it: a `,` or `=` would split the
/// flag value, and a `*` or `?` would widen the rule.
fn rule_pattern(text: &str) -> Result<String, String> {
    if text.contains([',', '=', '*', '?']) {
        return Err(format!("{text} cannot be written as a permission rule"));
    }
    Ok(text.to_owned())
}

/// The canonical spelling of the existing `path` as a `--permission` pattern.
fn canonical_rule_pattern(path: &Path) -> Result<String, String> {
    let resolved = path
        .canonicalize()
        .map_err(|error| format!("{}: {error}", path.display()))?;
    let text = resolved
        .to_str()
        .ok_or_else(|| format!("{} is not valid UTF-8", resolved.display()))?;
    // Tools never spell a path with the verbatim prefix of a Windows canonical path.
    let text = match text.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with(r"UNC\") => rest,
        _ => text,
    };
    rule_pattern(text)
}

/// The `--permission` rules that let a reflection child do its job under any session mode and keep
/// its edits inside its worktree. They go after the session's own rules, so they decide wherever
/// they match (the last matching rule wins); bash, eval and the rest keep the session's decision.
///
/// Every edit is denied first, whatever the session allows: a child without an OS sandbox once
/// patched the parent memory repository by its absolute path, and the leak blocked reflection for
/// a week. The child may then read and edit (`edit` covers edit, write, apply_patch and multiedit)
/// the memory homes of its worktree, and read the conversations file, which lies outside the
/// worktree. `read`
/// and `edit` are matched against the path as the model wrote it, not the resolved path, so each
/// home is allowed relative (`notes/*`, `./notes/*`) and under the worktree's canonical absolute
/// path. A wildcard matches `/` and `..` too, so the spellings with `..` under a home, which could
/// leave the worktree, are denied again after the allows. A path that no rule can carry fails the
/// whole set, and the child then runs under the session's mode alone.
fn worktree_permission_rules(worktree: &Path, conversations: &Path) -> Result<String, String> {
    let root = canonical_rule_pattern(worktree)?;
    let mut files = vec![canonical_rule_pattern(conversations)?];
    // The task names the file as given, and an external path is allowed only when every spelling
    // of it is.
    if conversations.is_absolute() {
        let given = rule_pattern(&conversations.to_string_lossy())?;
        if !files.contains(&given) {
            files.push(given);
        }
    }
    // Windows tools take `/` as well as `\`.
    let mut separators = vec![MAIN_SEPARATOR, '/'];
    separators.dedup();
    let mut homes = Vec::new();
    for separator in separators {
        let root = root.replace(MAIN_SEPARATOR, &separator.to_string());
        for home in MEMORY_HOMES {
            homes.push(format!("{root}{separator}{home}{separator}"));
            homes.push(format!("{home}{separator}"));
            homes.push(format!(".{separator}{home}{separator}"));
        }
    }
    let mut rules = vec!["edit=deny".to_owned()];
    for file in &files {
        rules.push(format!("read:{file}=allow"));
        rules.push(format!("external_directory:{file}=allow"));
    }
    for (wildcard, action) in [("*", "allow"), ("*..*", "deny")] {
        for permission in ["read", "edit"] {
            for home in &homes {
                rules.push(format!("{permission}:{home}{wildcard}={action}"));
            }
        }
    }
    Ok(rules.join(","))
}

/// Delete every changed file the child left empty: with file tools only it cannot remove a file, so
/// an emptied file is its deletion (omo #16172).
fn remove_emptied_files(store: &MemoryStore, worktree: &Path) -> Result<(), String> {
    for entry in store.status_in(worktree, &[])? {
        let target = worktree.join(&entry.path);
        let emptied = std::fs::symlink_metadata(&target)
            .is_ok_and(|metadata| metadata.is_file() && metadata.len() == 0);
        if emptied {
            std::fs::remove_file(&target).map_err(|error| format!("{}: {error}", entry.path))?;
        }
    }
    Ok(())
}

/// The dirty paths that held a run back, the first few by name.
fn dirty_detail(paths: &[String]) -> String {
    const NAMED: usize = 3;
    let named = paths
        .iter()
        .take(NAMED)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    match paths.len().saturating_sub(NAMED) {
        0 => format!("uncommitted memory edits: {named}"),
        more => format!("uncommitted memory edits: {named} and {more} more"),
    }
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
    /// The provider's error, when it refused the child's model for now; another model may work.
    refused: Option<String>,
}

impl Executed {
    fn new(outcome: ReflectionOutcome, files_changed: usize) -> Self {
        Self {
            outcome,
            files_changed,
            sandboxed: false,
            detail: None,
            refused: None,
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

/// Drop every line the run added that restates or contains a line the owner suppressed, reading
/// the suppressions under the writer lock (`session-policy.md` §10.6). Lines the file already had
/// at `HEAD` stay.
fn withhold_suppressed(
    store: &MemoryStore,
    worktree: &Path,
    paths: &BTreeSet<String>,
) -> Result<(), String> {
    let _guard = store.writer_lock("memory-reflection-suppressions")?;
    let suppressions = crate::owner_requests::Suppressions::load(store)?;
    if suppressions.is_empty() {
        return Ok(());
    }
    for path in paths {
        let target = worktree.join(path);
        let Ok(new) = std::fs::read_to_string(&target) else {
            continue;
        };
        let old = store.committed_text(path).unwrap_or_default();
        let mut existing: BTreeMap<&str, usize> = BTreeMap::new();
        for line in old.lines() {
            *existing.entry(line).or_default() += 1;
        }
        let kept: String = new
            .split_inclusive('\n')
            .filter(|line| {
                let key = line.trim_end_matches(['\n', '\r']);
                if let Some(count) = existing.get_mut(key)
                    && *count > 0
                {
                    *count -= 1;
                    return true;
                }
                !suppressions.withholds(line)
            })
            .collect();
        if kept != new {
            std::fs::write(&target, kept).map_err(|error| format!("{path}: {error}"))?;
        }
    }
    Ok(())
}

/// Whether a child serving `model` must load user extensions to find it. Only a model of a
/// provider the built-in catalog lists is sure to resolve without them; any other provider may be
/// one an extension registers, and a child with no model of its own picks a default that an
/// extension may provide too (omo #9175).
fn needs_extensions(model: Option<&str>) -> bool {
    let Some((provider, _)) = model.and_then(|model| model.split_once('/')) else {
        return true;
    };
    !maho_ai::providers::all::get_builtin_providers().contains(&provider)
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
    // The merge refuses a dirty repository after the model has run, so a leak that nothing commits
    // would discard every run; settle it before the child costs a model call.
    match crate::dirty_recovery::settle_parent(store, std::time::SystemTime::now()) {
        Ok(crate::dirty_recovery::ParentState::Clean) => {}
        Ok(crate::dirty_recovery::ParentState::Recovered { paths }) => {
            crate::engine::warn(&format!(
                "memory reflection {}: committed leaked memory edits: {}",
                run.run_id,
                paths.join(", ")
            ));
        }
        Ok(crate::dirty_recovery::ParentState::Dirty { paths }) => {
            return Executed {
                detail: Some(dirty_detail(&paths)),
                ..Executed::new(ReflectionOutcome::ParentDirty, 0)
            };
        }
        Err(error) => {
            return Executed {
                detail: Some(error),
                ..failed(0)
            };
        }
    }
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
        "--tools".to_owned(),
        REFLECTION_CHILD_TOOLS.to_owned(),
        "--thinking".to_owned(),
        config
            .text("/reflection/thinking")
            .unwrap_or_else(|| DEFAULT_CHILD_THINKING.to_owned()),
    ];
    if !needs_extensions(model) {
        args.push("--no-extensions".to_owned());
    }
    args.extend(
        REFLECTION_CHILD_DISCOVERY_OFF
            .iter()
            .map(|flag| (*flag).to_owned()),
    );
    args.push("--session-dir".to_owned());
    args.push(run_dir.join("session").to_string_lossy().into_owned());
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
    let mut protected = vec![store.memory_root()];
    protected.extend(crate::sandbox::protected_agent_paths(sandbox));
    let grants = crate::sandbox::Grants {
        run: vec![
            worktree.clone(),
            store.paths.repo.join(".git"),
            run_dir.clone(),
        ],
        protected,
    };
    let mut sandboxed = false;
    let mut detail = None;
    let mut wrapper = Vec::new();
    match crate::sandbox::plan(
        crate::sandbox::SandboxMode::from_config(config),
        sandbox,
        &grants,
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
    // With no UI to answer, an ask is a refusal: these rules let the child edit its worktree under
    // a session mode that asks first. Without them it runs under that mode alone.
    let extra_rules = match worktree_permission_rules(&worktree, &conversations) {
        Ok(rules) => Some(rules),
        Err(error) => {
            let reason = format!("worktree edits follow the session's mode alone: {error}");
            detail = Some(match detail.take() {
                Some(warning) => format!("{warning}; {reason}"),
                None => reason,
            });
            None
        }
    };
    let launch = ChildLaunch {
        worktree: worktree.clone(),
        args,
        env,
        timeout: Duration::from_secs(config.number("/reflection/timeout_minutes", 15).max(1) * 60),
        log: run_dir.join("child.log"),
        output: run_dir.join("child.log"),
        wrapper,
        extra_rules,
        without_repository_credentials: true,
    };
    let finish = |executed: Executed| Executed {
        sandboxed,
        detail: detail.clone(),
        ..executed
    };
    match child.run(&launch) {
        ChildExit::Exited { success: true } => {}
        ChildExit::Exited { success: false } => {
            return finish(Executed {
                refused: child_error(&launch.log)
                    .filter(|error| crate::facts_lane::provider_refused(error)),
                ..failed(0)
            });
        }
        ChildExit::StartFailed(_) => return finish(failed(0)),
        ChildExit::TimedOut => {
            return finish(Executed::new(ReflectionOutcome::TimedOut, 0));
        }
    }
    if let Err(error) = remove_emptied_files(store, &worktree) {
        crate::engine::warn(&format!("memory reflection {}: {error}", run.run_id));
        return finish(failed(0));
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
    if let Err(error) = withhold_suppressed(store, &worktree, &paths) {
        crate::engine::warn(&format!(
            "memory reflection {}: skipped, owner suppressions cannot be applied: {error}",
            run.run_id
        ));
        return failed(paths.len());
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
    let mut conflict = None;
    let merged = store
        .writer_lock("memory-reflection-merge")
        .and_then(|_guard| {
            if !store.status_in(&store.paths.repo, &list)?.is_empty() {
                return Ok(ReflectionOutcome::ParentDirty);
            }
            let subject = format!("merge(reflection): {trigger} {}", run.run_id);
            let merge_args: [&str; 6] = ["merge", "--no-ff", "--no-edit", "-m", &subject, &branch];
            let merge = store.merge_in(&store.paths.repo, &merge_args)?;
            if merge.success {
                return Ok(ReflectionOutcome::Merged);
            }
            let _ignored = store.git(&["merge", "--abort"]);
            if absorb_head(store, &worktree, &run_dir, &paths)? {
                if store.merge_in(&store.paths.repo, &merge_args)?.success {
                    return Ok(ReflectionOutcome::Merged);
                }
                let _ignored = store.git(&["merge", "--abort"]);
            }
            conflict = Some(format!("git merge: {}", merge.reason()));
            Ok(ReflectionOutcome::MergeConflict)
        });
    Executed {
        outcome: merged.unwrap_or(ReflectionOutcome::Failed),
        files_changed: paths.len(),
        sandboxed,
        detail: match (conflict, detail) {
            (Some(conflict), Some(warning)) => Some(format!("{conflict}; {warning}")),
            (conflict, warning) => conflict.or(warning),
        },
        refused: None,
    }
}

/// Bring the memory repository's current `HEAD` into the run branch inside the run's worktree, and
/// report whether the result is still valid memory.
///
/// The child works from the `HEAD` of its start, and the session's own memory edits keep committing
/// there while it runs; when both sides changed the same lines, most often by appending to the same
/// note, the merge into the repository conflicts and the whole run would be thrown away. Where the
/// two sides overlap git's `union` driver keeps both sides' lines, and the merged files are checked
/// again exactly like the child's own output, so a union that breaks a file's front matter is still
/// a conflict. The repository itself is not touched: everything happens on the run branch.
fn absorb_head(
    store: &MemoryStore,
    worktree: &Path,
    run_dir: &Path,
    paths: &BTreeSet<String>,
) -> Result<bool, String> {
    let head = store.git_ok(&store.paths.repo, &["rev-parse", "HEAD"])?;
    let attributes = run_dir.join("union.gitattributes");
    std::fs::write(&attributes, "* merge=union\n").map_err(|error| error.to_string())?;
    let union = format!("core.attributesFile={}", attributes.display());
    let merged = store.merge_in(worktree, &["-c", &union, "merge", "--no-edit", head.trim()])?;
    if !merged.success {
        let _ignored = store.git_in(worktree, &["merge", "--abort"]);
        return Ok(false);
    }
    Ok(invalid_changes(store, worktree, paths).is_empty())
}

fn previous_streak(store: &MemoryStore) -> usize {
    newest_record(store).map_or(0, |record| record.consecutive_failures)
}

const NEWEST_RECORD_SKEW_BUFFER: Duration = Duration::from_secs(60);

/// The newest run record of this identity.
///
/// Only opens completion files modified within [`NEWEST_RECORD_SKEW_BUFFER`] of the newest
/// completion file's `mtime` (plus any file whose `mtime` cannot be read), so growing completion
/// history does not force opening every historical completion record on every status refresh.
pub fn newest_record(store: &MemoryStore) -> Option<RunRecord> {
    let dir = store.paths.reflection.join("completions");
    let entries: Vec<(Option<std::time::SystemTime>, PathBuf)> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|entry| {
            let modified = entry.metadata().ok().and_then(|meta| meta.modified().ok());
            (modified, entry.path())
        })
        .collect();
    let cutoff = entries
        .iter()
        .filter_map(|(modified, _)| *modified)
        .max()
        .and_then(|newest| newest.checked_sub(NEWEST_RECORD_SKEW_BUFFER));
    entries
        .into_iter()
        .filter(|(modified, _)| match (modified, cutoff) {
            (Some(modified), Some(cutoff)) => *modified >= cutoff,
            _ => true,
        })
        .filter_map(|(_, path)| {
            #[cfg(test)]
            NEWEST_RECORD_FILE_READS.with(|reads| reads.set(reads.get() + 1));
            RunRecord::parse(&std::fs::read_to_string(path).ok()?).ok()
        })
        .max_by(|left, right| left.finished_at.cmp(&right.finished_at))
}

#[cfg(test)]
fn newest_record_full_scan(store: &MemoryStore) -> Option<RunRecord> {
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
        state.next_eligible_at = None;
        state.session_file_stamp = None;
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
    // Only what fits this run's budget is read, and only that is finalized below.
    let run = &ReservedRun {
        request: fit_to_budget(&run.request),
        ..run.clone()
    };
    let mut models = child_models(store, config).into_iter();
    let mut model = models.next();
    // Every attempt starts from a fresh worktree, so a refused model leaves nothing behind.
    let mut executed = loop {
        let executed = execute(store, config, child, run, model.as_deref(), sandbox);
        let Some(error) = &executed.refused else {
            break executed;
        };
        let Some(next) = models.next() else {
            break executed;
        };
        crate::engine::warn(&format!(
            "memory reflection {}: {} is unavailable, trying {next}: {error}",
            run.run_id,
            model.as_deref().unwrap_or("the default model"),
        ));
        model = Some(next);
    };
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
    if executed.outcome.is_failure() {
        let now_millis = crate::time_format::parse_millis(&finished_at).unwrap_or(0);
        for id in &run.request.conversation_ids {
            let state = crate::cursor::record_failure(&read_journal_state(store, id), now_millis);
            write_journal_state(store, id, &state);
        }
    }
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

/// The marker naming the active run that `run-lane` left behind because every machine-wide slot
/// was taken.
fn slot_wait_path(store: &MemoryStore) -> PathBuf {
    store.paths.reflection.join("slot-wait")
}

/// Whether the active run waits for a machine-wide slot that is free now, in which case the
/// caller must start `run-lane` again. Nothing else would: the run stays active with no runner,
/// and new triggers only merge into pending. The marker is consumed, so one settle relaunches
/// once; a run whose slot is still taken keeps waiting.
pub fn take_slot_wait(store: &MemoryStore, config: &EngineConfig) -> bool {
    let marker = slot_wait_path(store);
    let Ok(waiting) = std::fs::read_to_string(&marker) else {
        return false;
    };
    // A busy or unreadable scheduler keeps the marker for the next settle.
    let Ok(guard) = scheduler_lock(store) else {
        return false;
    };
    let Ok(state) = reservations(store, config).read_state() else {
        return false;
    };
    drop(guard);
    if state.active.is_none_or(|run| run.run_id != waiting.trim()) {
        let _stale = std::fs::remove_file(&marker);
        return false;
    }
    let free = crate::engine::take_slot(
        &reflection_slots_dir(store),
        config.number("/reflection/max_concurrent_runs", 1),
        "memory-reflection-slot-probe",
    )
    .is_some();
    free && std::fs::remove_file(&marker).is_ok()
}

/// Whether the active run has no runner, so the caller must start `run-lane`: it waits for a
/// machine-wide slot that is free now ([`take_slot_wait`]), or the process that held it is gone (a
/// crash, a reboot, a kill). Nothing else would start it, and every later request would only queue
/// behind it.
pub fn needs_runner(store: &MemoryStore, config: &EngineConfig) -> bool {
    needs_runner_with(
        store,
        config,
        &crate::stale_holder::SystemReflectionLockProbe,
    )
}

fn needs_runner_with(
    store: &MemoryStore,
    config: &EngineConfig,
    probe: &dyn crate::stale_holder::ReflectionLockProbe,
) -> bool {
    if slot_wait_path(store).exists() {
        return take_slot_wait(store, config);
    }
    let Ok(state) = reservations(store, config).read_state() else {
        return false;
    };
    let Some(active) = state.active else {
        return false;
    };
    // A run promoted from pending names no launcher until its runner claims it. If that runner is
    // in fact alive, the finalization lock keeps a second one from executing the run.
    active.launcher_pid.is_none()
        || matches!(
            crate::stale_holder::classify_reflection_launcher(&store.paths.reflection, probe),
            crate::stale_holder::LauncherVerdict::Gone { .. }
        )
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
            // The reservation stays active, and later triggers only merge into pending, so record
            // that it waits: a later settle of this identity starts `run-lane` again once a slot
            // is free (`take_slot_wait`).
            write_atomic(&slot_wait_path(store), active.run_id.as_bytes())?;
            return Ok(reports);
        };
        let _cleared = std::fs::remove_file(slot_wait_path(store));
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

    #[test]
    fn conversation_entries_give_the_same_transcript_without_tool_output() {
        let mut history = entries();
        history[0]["timestamp"] = "2026-01-01T00:00:00.000Z".into();
        history.push(serde_json::json!({"type": "message", "id": "a2", "message": {"role": "assistant", "content": [
            {"type": "text", "text": "one"}, {"type": "toolCall", "id": "c1", "name": "read", "arguments": {}}, {"type": "text", "text": "two"}
        ]}}));
        history.push(serde_json::json!({"type": "message", "id": "t1", "message": {"role": "toolResult", "content": [{"type": "text", "text": "tool output"}]}}));
        history.push(
            serde_json::json!({"type": "custom", "id": "n1", "customType": "note", "data": {}}),
        );
        let kept: Vec<Value> = history.iter().filter_map(conversation_entry).collect();
        assert_eq!(transcript_entries(&kept), transcript_entries(&history));
        assert_eq!(kept.len(), 3);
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
        let reserved = request_reflection(
            &store,
            &config,
            "s1",
            &entries(),
            None,
            &RunSelection::default(),
        )
        .expect("reserve");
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

    /// A run's worktree and its conversations file, which lies outside the worktree.
    fn run_paths(dir: &Path) -> (PathBuf, PathBuf) {
        let worktree = dir.join("worktrees").join("run-1");
        let run_dir = dir.join("runs").join("run-1");
        std::fs::create_dir_all(&worktree).expect("worktree");
        std::fs::create_dir_all(&run_dir).expect("run dir");
        let conversations = run_dir.join("conversations.md");
        std::fs::write(&conversations, "## Conversation s1\n").expect("conversations");
        (worktree, conversations)
    }

    fn launch_with(extra_rules: Option<String>) -> ChildLaunch {
        ChildLaunch {
            worktree: PathBuf::from("/w"),
            args: vec!["-p".to_owned(), "--".to_owned(), "go".to_owned()],
            env: Vec::new(),
            timeout: Duration::from_secs(1),
            log: PathBuf::from("/w/log"),
            output: PathBuf::from("/w/log"),
            wrapper: Vec::new(),
            extra_rules,
            without_repository_credentials: false,
        }
    }

    /// The variables a child's command removes from what it inherits.
    fn removed_env(command: &Command) -> Vec<String> {
        command
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(name, _)| name.to_string_lossy().into_owned())
            .collect()
    }

    /// omo #16172: a child launched without repository credentials has every credential name
    /// removed from its environment, inherited or not; any other launch inherits them. No launch
    /// inherits the repository mhc was started for.
    #[test]
    fn a_child_without_repository_credentials_has_them_removed_from_its_environment() {
        let child = ProcessChild {
            executable: PathBuf::from("/bin/mhc"),
            permissions: ChildPermissions::default(),
        };
        let removed = removed_env(&child.command(&launch_with(None)));
        for name in ["GIT_DIR", "GIT_INDEX_FILE"] {
            assert!(
                removed.iter().any(|removed| removed == name),
                "{name}: {removed:?}"
            );
        }
        assert!(
            !removed
                .iter()
                .any(|removed| REPOSITORY_CREDENTIAL_NAMES.contains(&removed.as_str())),
            "{removed:?}"
        );
        let launch = ChildLaunch {
            without_repository_credentials: true,
            ..launch_with(None)
        };
        let removed = removed_env(&child.command(&launch));
        for name in [
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "GH_ENTERPRISE_TOKEN",
            "GITHUB_ENTERPRISE_TOKEN",
            "GITLAB_TOKEN",
            "SSH_AUTH_SOCK",
            "SSH_ASKPASS",
        ] {
            assert!(
                removed.iter().any(|removed| removed == name),
                "{name}: {removed:?}"
            );
        }
    }

    /// Inherited `GIT_*` variables and credential names in any case are scrubbed; model provider
    /// keys and unrelated variables stay.
    #[test]
    fn inherited_git_variables_are_scrubbed_and_model_keys_kept() {
        let inherited = [
            "GIT_ASKPASS",
            "git_config_parameters",
            "Github_Token",
            "ANTHROPIC_API_KEY",
            "PATH",
            "MY_GIT_HOME",
        ]
        .map(std::ffi::OsString::from);
        let removed: Vec<String> = repository_credentials(inherited)
            .into_iter()
            .map(|name| name.to_string_lossy().into_owned())
            .collect();
        for name in ["GIT_ASKPASS", "git_config_parameters", "Github_Token"] {
            assert!(
                removed.iter().any(|removed| removed == name),
                "{name}: {removed:?}"
            );
        }
        for name in ["ANTHROPIC_API_KEY", "PATH", "MY_GIT_HOME"] {
            assert!(
                !removed.iter().any(|removed| removed == name),
                "{name}: {removed:?}"
            );
        }
    }

    /// A child's command line, the program first.
    fn command_line(child: &ProcessChild, launch: &ChildLaunch) -> Vec<String> {
        let command = child.command(launch);
        std::iter::once(command.get_program())
            .chain(command.get_args())
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    /// A lane child's command line puts the session's permission flags after the sandbox prefix
    /// and the executable, ahead of the launch's own arguments; an empty mode adds none.
    #[test]
    fn a_process_child_runs_under_the_session_permission_mode() {
        let launch = ChildLaunch {
            wrapper: vec!["bwrap".to_owned(), "--ro-bind".to_owned()],
            ..launch_with(None)
        };
        let mut child = ProcessChild {
            executable: PathBuf::from("/bin/mhc"),
            permissions: ChildPermissions::default(),
        };
        assert_eq!(
            command_line(&child, &launch),
            ["bwrap", "--ro-bind", "/bin/mhc", "-p", "--", "go"]
        );
        child.permissions = ChildPermissions {
            preset: Some("read-only".to_owned()),
            exclude_tools: vec!["computer".to_owned()],
            ..ChildPermissions::default()
        };
        assert_eq!(
            command_line(&child, &launch),
            [
                "bwrap",
                "--ro-bind",
                "/bin/mhc",
                "--exclude-tools",
                "computer",
                "--permission-preset",
                "read-only",
                "-p",
                "--",
                "go"
            ]
        );
    }

    /// A dirty memory repository is settled before the child launches: an edit someone may still be
    /// making holds the run back without a model call, and a stale leaked edit is committed and the
    /// run goes ahead.
    #[test]
    fn a_dirty_repository_is_settled_before_the_child_launches() {
        for (stale, launched, outcome) in [
            (false, 0, ReflectionOutcome::ParentDirty),
            (true, 1, ReflectionOutcome::NoChanges),
        ] {
            let dir = tempfile::tempdir().expect("dir");
            let store = store(dir.path());
            let config = sandbox_config("off");
            let leak = store.paths.repo.join("notes/leak.md");
            std::fs::create_dir_all(leak.parent().expect("parent")).expect("dir");
            std::fs::write(&leak, "---\ndescription: a leaked note\n---\nLeaked.\n").expect("leak");
            if stale {
                let old = std::time::SystemTime::now()
                    - crate::dirty_recovery::RECOVERY_AGE
                    - Duration::from_secs(60);
                std::fs::File::options()
                    .write(true)
                    .open(&leak)
                    .and_then(|file| file.set_modified(old))
                    .expect("age the leak");
            }
            request_reflection(
                &store,
                &config,
                "s1",
                &entries(),
                None,
                &RunSelection::default(),
            )
            .expect("reserve");
            let child = Recording::new(Vec::new());
            let reports = run_with(&store, &config, &child, false);
            assert_eq!(child.launches().len(), launched, "stale {stale}");
            assert_eq!(
                reports
                    .iter()
                    .map(|report| report.outcome)
                    .collect::<Vec<_>>(),
                [outcome],
                "stale {stale}"
            );
            let clean = store
                .status_in(&store.paths.repo, &[])
                .expect("status")
                .is_empty();
            assert_eq!(clean, stale, "stale {stale}");
        }
    }

    /// The reflection child of a read-only session gets the session's preset, then a single
    /// `--permission` value: the session's rules, then the worktree rules, which therefore decide
    /// where they match. They open with a deny of every edit, the last allow among them is an edit
    /// allow for the worktree, and only the denies of `..` spellings follow it.
    #[test]
    fn the_worktree_rules_follow_the_session_rules_in_one_permission_value() {
        let dir = tempfile::tempdir().expect("dir");
        let (worktree, conversations) = run_paths(dir.path());
        let rules = worktree_permission_rules(&worktree, &conversations).expect("rules");
        let child = ProcessChild {
            executable: PathBuf::from("/bin/mhc"),
            permissions: ChildPermissions {
                preset: Some("read-only".to_owned()),
                rules: Some("bash:git status=allow".to_owned()),
                exclude_tools: vec!["computer".to_owned()],
                ..ChildPermissions::default()
            },
        };
        let value = format!("bash:git status=allow,{rules}");
        assert_eq!(
            command_line(&child, &launch_with(Some(rules))),
            [
                "/bin/mhc",
                "--exclude-tools",
                "computer",
                "--permission-preset",
                "read-only",
                "--permission",
                value.as_str(),
                "-p",
                "--",
                "go"
            ]
        );
        let entries: Vec<&str> = value.split(',').collect();
        assert_eq!(entries[1], "edit=deny", "{value}");
        let root = canonical_rule_pattern(&worktree).expect("root");
        let allow = format!("edit:{root}{MAIN_SEPARATOR}notes{MAIN_SEPARATOR}*=allow");
        assert!(entries[1..].contains(&allow.as_str()), "{value}");
        let last_allow = entries
            .iter()
            .rposition(|entry| entry.ends_with("=allow"))
            .expect("an allow");
        assert!(entries[last_allow].starts_with("edit:"), "{value}");
        assert!(
            entries[last_allow + 1..]
                .iter()
                .all(|entry| entry.ends_with("*..*=deny")),
            "{value}"
        );
    }

    /// Against the real permission evaluation, under a read-only session and under plan rules: the
    /// worktree rules let the child edit (apply_patch included) and read the memory homes of its
    /// worktree and read its conversations file, deny every other edit, leave bash and eval to the
    /// session's decision, and deny a spelling with `..` under a home.
    #[cfg(unix)]
    #[test]
    fn the_worktree_rules_open_the_worktree_and_nothing_else() {
        use maho_ext_permission_system::{
            cli::{parse_permission_flag, parse_permission_preset_flag},
            config::{DEFAULT_PERMISSION_PRESET, rules_for_preset},
            events::PermissionEventEmitter,
            parsers::{ShellKind, create_builtin_parser_registry_in},
            service::{DecisionOptions, PermissionService},
            types::Action,
        };

        let dir = tempfile::tempdir().expect("dir");
        let (worktree, conversations) = run_paths(dir.path());
        let rules = worktree_permission_rules(&worktree, &conversations).expect("rules");
        let root = worktree.canonicalize().expect("canonical");
        let home = dir.path().join("home");
        let registry =
            create_builtin_parser_registry_in(&dir.path().join("agent"), ShellKind::Bash);
        // What a child resolves from its command line: the default preset, then
        // `--permission-preset`, then `--permission` (no settings file adds rules here).
        let resolve = |argv: &[String]| {
            let flag = |name: &str| {
                let at = argv.iter().position(|arg| arg == name)?;
                Some(argv[at + 1].as_str())
            };
            let mut resolved = rules_for_preset(DEFAULT_PERMISSION_PRESET);
            if let Some(preset) = flag("--permission-preset") {
                let preset = parse_permission_preset_flag(preset).expect("preset");
                resolved.extend(rules_for_preset(preset));
            }
            if let Some(value) = flag("--permission") {
                resolved.extend(parse_permission_flag(value));
            }
            PermissionService::new(resolved, Vec::new(), PermissionEventEmitter::default())
        };
        // A call runs only when every request it makes is allowed: with no UI an ask refuses it.
        let decide = |service: &PermissionService, tool: &str, input: &Value| {
            let mut action = Action::Allow;
            for request in registry.parse(tool, input, (root.as_path(), home.as_path())) {
                let options = DecisionOptions {
                    rule_aliases: request.rule_aliases.clone(),
                    original_paths: request.original_paths.clone(),
                    executed: request.executed.clone(),
                };
                for pattern in &request.patterns {
                    let decision = service.decide(&request.permission, pattern, &options);
                    match decision.action {
                        Action::Deny => return Action::Deny,
                        Action::Ask if !request.auto_approve_ask => action = Action::Ask,
                        Action::Ask | Action::Allow => {}
                    }
                }
            }
            action
        };
        let elsewhere = dir.path().join("elsewhere").join("notes.md");
        let inside = [
            "notes/testing.md".to_owned(),
            "./system/self-aware.md".to_owned(),
            format!("{}/reference/self/observations.md", root.display()),
        ];
        let outside = [
            "README.md".to_owned(),
            "../escape.md".to_owned(),
            format!("{}/.git", root.display()),
            elsewhere.display().to_string(),
        ];
        let escapes = [
            "notes/../../escape.md".to_owned(),
            format!("{}/notes/../../escape.md", root.display()),
        ];
        let plan_rules = "edit=deny,bash=deny,eval=deny,ast_grep_replace=deny";
        let read_only = ChildPermissions {
            preset: Some("read-only".to_owned()),
            ..ChildPermissions::default()
        };
        let plan = ChildPermissions {
            rules: Some(plan_rules.to_owned()),
            ..ChildPermissions::default()
        };
        for (session, refused) in [(read_only, Action::Ask), (plan, Action::Deny)] {
            let parent = resolve(&session.args());
            let process = ProcessChild {
                executable: PathBuf::from("/bin/mhc"),
                permissions: session,
            };
            let child = resolve(&command_line(&process, &launch_with(Some(rules.clone()))));
            for path in &inside {
                let call = serde_json::json!({"path": path, "content": "x"});
                assert_eq!(decide(&parent, "write", &call), refused, "{path}");
                for tool in ["write", "edit", "read"] {
                    assert_eq!(decide(&child, tool, &call), Action::Allow, "{tool} {path}");
                }
            }
            for path in &outside {
                let call = serde_json::json!({"path": path, "content": "x"});
                assert_eq!(decide(&parent, "write", &call), refused, "{path}");
                assert_eq!(decide(&child, "write", &call), Action::Deny, "{path}");
            }
            let patch = |path: &str| serde_json::json!({"input": format!("*** Begin Patch\n*** Add File: {path}\n+x\n*** End Patch\n")});
            assert_eq!(
                decide(&child, "apply_patch", &patch("notes/testing.md")),
                Action::Allow
            );
            assert_eq!(
                decide(
                    &child,
                    "apply_patch",
                    &patch(&elsewhere.display().to_string())
                ),
                Action::Deny
            );
            for path in &escapes {
                let call = serde_json::json!({"path": path, "content": "x"});
                assert_eq!(decide(&child, "write", &call), Action::Deny, "{path}");
                assert_eq!(decide(&child, "read", &call), Action::Deny, "{path}");
            }
            let bash = serde_json::json!({"command": "git status"});
            assert_eq!(decide(&parent, "bash", &bash), refused);
            assert_eq!(decide(&child, "bash", &bash), refused);
            let eval = serde_json::json!({"code": "1 + 1"});
            assert_eq!(decide(&parent, "eval", &eval), refused);
            assert_eq!(decide(&child, "eval", &eval), refused);
            let read = serde_json::json!({"path": conversations.display().to_string()});
            assert_eq!(decide(&child, "read", &read), Action::Allow);
        }
    }

    #[test]
    fn a_file_without_a_description_fails_and_leaves_the_repo_alone() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let config = EngineConfig::default();
        let head = store.head();
        request_reflection(
            &store,
            &config,
            "s1",
            &entries(),
            None,
            &RunSelection::default(),
        )
        .expect("reserve");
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
        request_reflection(
            &store,
            &config,
            "s1",
            &entries(),
            None,
            &RunSelection::default(),
        )
        .expect("reserve");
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

    struct TimesOut;

    impl ReflectionChild for TimesOut {
        fn run(&self, _launch: &ChildLaunch) -> ChildExit {
            ChildExit::TimedOut
        }
    }

    #[test]
    fn a_backlog_larger_than_one_run_is_read_over_several_runs() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let config = EngineConfig::default();
        let third = MAX_PAYLOAD_CHARS * 2 / 5;
        let mut backlog = vec![
            serde_json::json!({"type": "message", "id": "u1", "message": {"role": "user", "content": "start"}}),
        ];
        for (id, fill) in [("a1", "x"), ("a2", "y"), ("a3", "z")] {
            backlog.push(serde_json::json!({"type": "message", "id": id, "message": {"role": "assistant", "content": [{"type": "text", "text": fill.repeat(third)}]}}));
        }
        let note = Writes(vec![(
            "notes/testing.md",
            "---\ndescription: testing habits\n---\nRun the tests before committing.\n",
        )]);
        let first = request_reflection(
            &store,
            &config,
            "s1",
            &backlog,
            None,
            &RunSelection::default(),
        )
        .expect("reserve");
        let reports = run_lane(&store, &config, &note).expect("run");
        assert_eq!(reports[0].outcome, ReflectionOutcome::Merged);
        let read = std::fs::read_to_string(
            store
                .paths
                .reflection
                .join("runs")
                .join(&first.run.run_id)
                .join("conversations.md"),
        )
        .expect("payload");
        assert!(read.contains(&"y".repeat(third)));
        assert!(!read.contains(&"z".repeat(third)));
        assert_eq!(
            read_journal_state(&store, "s1")
                .reflected_through_message_id
                .as_deref(),
            Some("a2")
        );
        request_reflection(
            &store,
            &config,
            "s1",
            &backlog,
            None,
            &RunSelection::default(),
        )
        .expect("reserve");
        run_lane(&store, &config, &Writes(Vec::new())).expect("run");
        assert_eq!(
            read_journal_state(&store, "s1")
                .reflected_through_message_id
                .as_deref(),
            Some("a3")
        );
    }

    #[test]
    fn a_timed_out_run_holds_automatic_reflection_back_but_not_a_manual_one() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let view = serde_json::json!({"memory": {"reflection": {"trigger": {"step_count": 1}}}});
        let config = EngineConfig::for_identity(&view, &store.identity);
        on_settled(&store, &config, "s1", &entries(), None)
            .expect("settle")
            .expect("reserved");
        let reports = run_lane(&store, &config, &TimesOut).expect("run");
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].outcome, ReflectionOutcome::TimedOut);
        let state = read_journal_state(&store, "s1");
        assert_eq!(state.consecutive_failures, Some(1));
        assert!(state.next_eligible_at.is_some());
        let again = on_settled(&store, &config, "s1", &entries(), None).expect("settle");
        assert!(again.is_none(), "relaunched right after a timeout");
        let manual = request_reflection(
            &store,
            &config,
            "s1",
            &entries(),
            None,
            &RunSelection::default(),
        )
        .expect("reserve");
        assert_eq!(manual.status, "active");
    }

    const LOG_SEED: &str = "---\ndescription: running log\n---\n- first\n";

    /// Appends to the same note as the child while it runs, as a session's own memory edit does.
    struct RacesTheSession {
        dir: PathBuf,
    }

    impl ReflectionChild for RacesTheSession {
        fn run(&self, launch: &ChildLaunch) -> ChildExit {
            std::fs::write(
                launch.worktree.join("notes/log.md"),
                format!("{LOG_SEED}- from reflection\n"),
            )
            .expect("write");
            let session = MemoryStore::new(&self.dir, "proj-12345678");
            std::fs::write(
                session.paths.repo.join("notes/log.md"),
                format!("{LOG_SEED}- from the session\n"),
            )
            .expect("write");
            session
                .commit_paths_in(
                    &session.paths.repo,
                    &["notes/log.md".to_owned()],
                    "memory: session edit",
                )
                .expect("commit");
            ChildExit::Exited { success: true }
        }
    }

    #[test]
    fn a_run_whose_note_the_session_appended_to_meanwhile_still_merges() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let config = EngineConfig::default();
        std::fs::create_dir_all(store.paths.repo.join("notes")).expect("dir");
        std::fs::write(store.paths.repo.join("notes/log.md"), LOG_SEED).expect("seed");
        store
            .commit_paths_in(&store.paths.repo, &["notes/log.md".to_owned()], "seed")
            .expect("seed commit");
        request_reflection(
            &store,
            &config,
            "s1",
            &entries(),
            None,
            &RunSelection::default(),
        )
        .expect("reserve");
        let child = RacesTheSession {
            dir: dir.path().to_path_buf(),
        };
        let reports = run_lane(&store, &config, &child).expect("run");
        assert_eq!(reports[0].outcome, ReflectionOutcome::Merged);
        let note = std::fs::read_to_string(store.paths.repo.join("notes/log.md")).expect("note");
        assert!(note.contains("- from reflection\n"), "{note}");
        assert!(note.contains("- from the session\n"), "{note}");
        assert!(branches(&store).trim().is_empty());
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
        let reserved = request_reflection(
            store,
            config,
            "s1",
            &entries(),
            None,
            &RunSelection::default(),
        )
        .expect("reserve");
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

    /// A run whose holder died is due a new runner, so a request queued behind it is not stranded; a
    /// run that is still held, or no run at all, is not.
    #[test]
    fn only_a_run_whose_holder_is_gone_needs_a_new_runner() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let config = EngineConfig::default();
        assert!(!needs_runner_with(&store, &config, &Probe { alive: false }));
        orphan(&store, &config);
        assert!(!needs_runner_with(&store, &config, &Probe { alive: true }));
        assert!(needs_runner_with(&store, &config, &Probe { alive: false }));
        let queued = request_dream(
            &store,
            &config,
            "s2",
            &entries(),
            None,
            DreamOrigin::Manual,
            &RunSelection::default(),
        )
        .expect("reserve")
        .expect("a manual dream");
        assert_eq!(queued.status, "pending");
        assert!(needs_runner_with(&store, &config, &Probe { alive: false }));
        // A run promoted from pending has no recorded launcher yet.
        let mut state = reservations(&store, &config).read_state().expect("state");
        state.active.as_mut().expect("active").launcher_pid = None;
        crate::reflection_reservation::write_state(
            &ReservationPaths::under(&store.paths.reflection),
            &state,
        )
        .expect("write");
        assert!(needs_runner_with(&store, &config, &Probe { alive: true }));
    }

    #[test]
    fn no_active_reservation_means_nothing_to_run() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let reports = run_lane(&store, &EngineConfig::default(), &Writes(Vec::new())).expect("run");
        assert!(reports.is_empty());
    }

    fn write_session(dir: &Path, id: &str, text: &str) {
        let lines = [
            serde_json::json!({"type": "session", "id": id}),
            serde_json::json!({"type": "message", "id": format!("{id}-u"), "message": {"role": "user", "content": text}}),
            serde_json::json!({"type": "message", "id": format!("{id}-a"), "message": {"role": "assistant", "content": [{"type": "text", "text": "Done."}]}}),
        ];
        let body: String = lines.iter().map(|line| format!("{line}\n")).collect();
        std::fs::write(dir.join(format!("{id}.jsonl")), body).expect("session file");
    }

    fn active_request(store: &MemoryStore) -> ReflectionRequest {
        reservations(store, &EngineConfig::default())
            .read_state()
            .expect("state")
            .active
            .expect("an active run")
            .request
    }

    #[test]
    fn a_dream_over_the_three_newest_conversations_reserves_three_ids() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(&dir.path().join("memory"));
        let sessions = dir.path().join("sessions");
        std::fs::create_dir_all(&sessions).expect("sessions");
        write_session(&sessions, "older-1", "We ship on Tuesdays.");
        write_session(&sessions, "older-2", "The staging host is slow.");
        write_session(&sessions, "older-3", "Lint with clippy.");
        let selection = RunSelection {
            recent: Some(3),
            ..RunSelection::default()
        };
        request_dream(
            &store,
            &EngineConfig::default(),
            "s1",
            &entries(),
            Some(&sessions),
            DreamOrigin::Manual,
            &selection,
        )
        .expect("reserve")
        .expect("a run");
        let request = active_request(&store);
        assert_eq!(request.conversation_ids.len(), 3);
        assert_eq!(request.conversation_ids[0], "s1");
        assert_eq!(request.recent_n, Some(3));
        assert_eq!(request.focus, None);
    }

    #[test]
    fn a_reflection_over_named_conversations_needs_their_session_files() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(&dir.path().join("memory"));
        let sessions = dir.path().join("sessions");
        std::fs::create_dir_all(&sessions).expect("sessions");
        write_session(&sessions, "a", "Use the fish shell.");
        let unknown = RunSelection {
            conversations: Some(vec!["a".to_owned(), "ghost".to_owned()]),
            ..RunSelection::default()
        };
        let error = request_reflection(
            &store,
            &EngineConfig::default(),
            "s1",
            &entries(),
            Some(&sessions),
            &unknown,
        )
        .expect_err("an unknown conversation");
        assert!(error.contains("ghost"), "{error}");

        let known = RunSelection {
            conversations: Some(vec!["a".to_owned(), "s1".to_owned()]),
            focus: Some("hello".to_owned()),
            ..RunSelection::default()
        };
        request_reflection(
            &store,
            &EngineConfig::default(),
            "s1",
            &entries(),
            Some(&sessions),
            &known,
        )
        .expect("reserve");
        let request = active_request(&store);
        assert_eq!(request.conversation_ids, ["a", "s1"]);
        assert_eq!(request.snapshots.len(), 2);
        assert_eq!(request.focus.as_deref(), Some("hello"));
    }

    #[test]
    fn a_dream_from_a_missing_transcript_names_the_path() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let selection = RunSelection {
            transcript: Some(dir.path().join("missing.jsonl")),
            ..RunSelection::default()
        };
        let error = request_dream(
            &store,
            &EngineConfig::default(),
            "s1",
            &entries(),
            None,
            DreamOrigin::Manual,
            &selection,
        )
        .expect_err("a missing transcript");
        assert!(error.contains("missing.jsonl"), "{error}");
    }

    #[test]
    fn a_dream_from_a_transcript_stages_it_and_writes_into_the_target_document() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(&dir.path().join("memory"));
        write_session(dir.path(), "exported", "Releases are cut from main.");
        let selection = RunSelection {
            transcript: Some(dir.path().join("exported.jsonl")),
            target_doc: Some("notes/release.md".to_owned()),
            ..RunSelection::default()
        };
        request_dream(
            &store,
            &EngineConfig::default(),
            "s1",
            &entries(),
            None,
            DreamOrigin::Manual,
            &selection,
        )
        .expect("reserve")
        .expect("a run");
        let request = active_request(&store);
        assert_eq!(request.conversation_ids.len(), 1);
        assert_ne!(request.conversation_ids[0], "exported");
        assert!(
            store
                .paths
                .transcripts
                .join(format!("{}.jsonl", request.conversation_ids[0]))
                .is_file()
        );
        assert_eq!(request.target_doc.as_deref(), Some("notes/release.md"));
        assert!(instructions(&request).contains("notes/release.md"));
    }

    #[test]
    fn a_worktree_no_reservation_owns_is_an_orphan_and_is_removed() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        assert_eq!(orphan_runs(&store), Ok(Vec::new()));
        let leftover = store.paths.worktrees.join("reflection-run-9");
        std::fs::create_dir_all(&leftover).expect("leftover directory");
        assert_eq!(orphan_runs(&store), Ok(vec!["reflection-run-9".to_owned()]));
        assert_eq!(
            remove_orphan_runs(&store),
            Ok(vec!["reflection-run-9".to_owned()])
        );
        assert!(!leftover.exists());
        assert_eq!(orphan_runs(&store), Ok(Vec::new()));
    }

    #[test]
    fn the_worktree_of_the_active_run_is_not_an_orphan() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let run_id = orphan(&store, &EngineConfig::default());
        assert!(store.paths.worktrees.join(&run_id).exists());
        assert_eq!(orphan_runs(&store), Ok(Vec::new()));
    }

    struct Recording {
        writes: Vec<(&'static str, &'static str)>,
        launches: std::sync::Mutex<Vec<ChildLaunch>>,
    }

    impl Recording {
        fn new(writes: Vec<(&'static str, &'static str)>) -> Self {
            Self {
                writes,
                launches: std::sync::Mutex::default(),
            }
        }

        fn launches(&self) -> Vec<ChildLaunch> {
            self.launches.lock().expect("launch").clone()
        }
    }

    impl ReflectionChild for Recording {
        fn run(&self, launch: &ChildLaunch) -> ChildExit {
            self.launches.lock().expect("launch").push(launch.clone());
            Writes(self.writes.clone()).run(launch)
        }
    }

    /// A Linux host with or without a working `bwrap`, whose home is a temp dir.
    struct FakeHost(bool, PathBuf);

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

        fn home(&self) -> PathBuf {
            self.1.clone()
        }

        fn var(&self, _key: &str) -> Option<String> {
            None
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
            &FakeHost(bwrap, store.memory_root().join("home")),
        )
        .expect("run")
    }

    /// The child gets the worktree rules, unless a run path holds a character that no
    /// `--permission` rule can carry (`,` and `=` split the flag value): then it gets none and
    /// runs under the session's mode alone, and the run records why.
    #[test]
    fn a_worktree_path_no_permission_rule_can_carry_gets_no_rules_and_says_so() {
        for (name, carried) in [("memory", true), ("mem,ory", false), ("mem=ory", false)] {
            let dir = tempfile::tempdir().expect("dir");
            let root = dir.path().join(name);
            std::fs::create_dir_all(&root).expect("root");
            let store = store(&root);
            let config = sandbox_config("off");
            request_reflection(
                &store,
                &config,
                "s1",
                &entries(),
                None,
                &RunSelection::default(),
            )
            .expect("reserve");
            let child = Recording::new(Vec::new());
            let reports = run_with(&store, &config, &child, false);
            assert_eq!(reports[0].outcome, ReflectionOutcome::NoChanges, "{name}");
            let rules = child.launches()[0].extra_rules.clone();
            assert_eq!(rules.is_some(), carried, "{name}");
            if let Some(rules) = rules {
                assert!(rules.contains("edit:notes/*=allow"), "{rules}");
            }
            let detail = newest_record(&store)
                .and_then(|record| record.detail)
                .unwrap_or_default();
            assert_eq!(
                detail.contains("cannot be written as a permission rule"),
                !carried,
                "{name}: {detail}"
            );
        }
    }

    #[test]
    fn sandbox_off_starts_the_child_without_a_wrapper() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let config = sandbox_config("off");
        request_reflection(
            &store,
            &config,
            "s1",
            &entries(),
            None,
            &RunSelection::default(),
        )
        .expect("reserve");
        let child = Recording::new(Vec::new());
        run_with(&store, &config, &child, true);
        let launches = child.launches();
        assert_eq!(launches.len(), 1);
        assert!(launches[0].wrapper.is_empty());
        assert!(!newest_record(&store).expect("record").sandboxed);
    }

    /// omo #16172: the reflection child gets the memory-scoped file tools only (no shell, so no git),
    /// starts without repository credentials, and gets the conversations as a file instead of
    /// forking the parent session.
    #[test]
    fn a_reflection_child_gets_file_tools_only_and_no_repository_credentials() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let config = sandbox_config("off");
        request_reflection(
            &store,
            &config,
            "s1",
            &entries(),
            None,
            &RunSelection::default(),
        )
        .expect("reserve");
        let child = Recording::new(Vec::new());
        run_with(&store, &config, &child, false);
        let launches = child.launches();
        assert_eq!(launches.len(), 1);
        let args = &launches[0].args;
        let tools = args
            .iter()
            .position(|arg| arg == "--tools")
            .and_then(|at| args.get(at + 1))
            .expect("a --tools allowlist");
        assert_eq!(tools, "read,grep,find,ls,edit,write,apply_patch");
        assert!(
            !args.iter().any(|arg| arg == "--fork" || arg == "--session"),
            "{args:?}"
        );
        assert!(launches[0].without_repository_credentials);
    }

    /// A reflection or dream child starts with discovery off (oh-my-openagent `spawn-payload.ts`):
    /// none of the person's skills, prompt templates or context files reach it, and no user
    /// extension does either, unless its model may come from one (omo #9175). The machine-consumed
    /// arguments are pinned in order; the task line after `--` is prose and is not.
    #[test]
    fn a_reflection_child_starts_with_discovery_off() {
        for (model, no_extensions) in [
            // A provider of the built-in catalog resolves without extensions.
            (Some("anthropic/claude-sonnet-4-5"), true),
            // Any other provider may be one an extension registers.
            (Some("acme/small"), false),
            // With no model the child picks its own default, which an extension may provide.
            (None, false),
        ] {
            let dir = tempfile::tempdir().expect("dir");
            let store = store(dir.path());
            let config = sandbox_config("off");
            if let Some(model) = model {
                remember_session_model(&store, Some(model), &[]);
            }
            request_reflection(
                &store,
                &config,
                "s1",
                &entries(),
                None,
                &RunSelection::default(),
            )
            .expect("reserve");
            let child = Recording::new(Vec::new());
            run_with(&store, &config, &child, false);
            let launches = child.launches();
            assert_eq!(launches.len(), 1, "{model:?}");
            let run_dir = launches[0].log.parent().expect("run directory");
            let in_run = |name: &str| run_dir.join(name).to_string_lossy().into_owned();
            let mut expected: Vec<String> = [
                "-p",
                "--mode",
                "text",
                "--tools",
                REFLECTION_CHILD_TOOLS,
                "--thinking",
                DEFAULT_CHILD_THINKING,
            ]
            .map(str::to_owned)
            .to_vec();
            if no_extensions {
                expected.push("--no-extensions".to_owned());
            }
            expected.extend(
                [
                    "--no-skills",
                    "--no-prompt-templates",
                    "--no-context-files",
                    "--session-dir",
                ]
                .map(str::to_owned),
            );
            expected.push(in_run("session"));
            if let Some(model) = model {
                expected.extend(["--model".to_owned(), model.to_owned()]);
            }
            expected.extend([
                "--append-system-prompt".to_owned(),
                in_run("instructions.md"),
                "--".to_owned(),
            ]);
            let args = &launches[0].args;
            assert_eq!(
                args.split_last().map(|(_task_line, flags)| flags),
                Some(expected.as_slice()),
                "{model:?}"
            );
        }
    }

    /// A child with file tools only cannot remove a file, so a note it leaves empty is deleted and
    /// the deletion merges.
    #[test]
    fn a_note_the_child_empties_is_deleted() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let config = EngineConfig::default();
        std::fs::create_dir_all(store.paths.repo.join("notes")).expect("dir");
        std::fs::write(
            store.paths.repo.join("notes/stale.md"),
            "---\ndescription: a stale note\n---\nNo longer true.\n",
        )
        .expect("seed");
        store
            .commit_paths_in(&store.paths.repo, &["notes/stale.md".to_owned()], "seed")
            .expect("seed commit");
        request_reflection(
            &store,
            &config,
            "s1",
            &entries(),
            None,
            &RunSelection::default(),
        )
        .expect("reserve");
        let child = Writes(vec![("notes/stale.md", "")]);
        let reports = run_lane(&store, &config, &child).expect("run");
        assert_eq!(reports[0].outcome, ReflectionOutcome::Merged);
        assert!(!store.paths.repo.join("notes/stale.md").exists());
        assert!(store.committed_text("notes/stale.md").is_none());
    }

    #[test]
    fn sandbox_required_wraps_the_child_in_bwrap() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let config = sandbox_config("required");
        request_reflection(
            &store,
            &config,
            "s1",
            &entries(),
            None,
            &RunSelection::default(),
        )
        .expect("reserve");
        let child = Recording::new(Vec::new());
        run_with(&store, &config, &child, true);
        let launches = child.launches();
        assert_eq!(launches.len(), 1);
        assert_eq!(
            launches[0].wrapper.first().map(String::as_str),
            Some("/usr/bin/bwrap")
        );
        assert!(newest_record(&store).expect("record").sandboxed);
        // The child is a whole session: its agent home stays writable, the store does not.
        let home = store.memory_root().join("home");
        let bound = |flag: &str, path: &Path| {
            let path = maho_support::canonicalize_lenient(path);
            let path = path.to_string_lossy().into_owned();
            launches[0]
                .wrapper
                .windows(3)
                .position(|w| w[0] == flag && w[1] == path && w[2] == path)
        };
        let agent_home = bound("--bind", &home.join(".omo")).expect("agent home");
        let memory = bound("--ro-bind", &store.memory_root()).expect("memory root");
        let worktree = bound("--bind", &store.paths.repo.join(".git")).expect("git dir");
        assert!(
            agent_home < memory && memory < worktree,
            "{:?}",
            launches[0]
        );
    }

    #[test]
    fn sandbox_required_without_bwrap_fails_without_starting_the_child() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let config = sandbox_config("required");
        request_reflection(
            &store,
            &config,
            "s1",
            &entries(),
            None,
            &RunSelection::default(),
        )
        .expect("reserve");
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
        request_reflection(
            &store,
            &config,
            "s1",
            &entries(),
            None,
            &RunSelection::default(),
        )
        .expect("reserve");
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
        let reserved = request_reflection(
            &store,
            &config,
            "s1",
            &entries(),
            None,
            &RunSelection::default(),
        )
        .expect("reserve");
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
        let reserved = request_reflection(
            &store,
            &config,
            "s1",
            &entries(),
            None,
            &RunSelection::default(),
        )
        .expect("reserve");
        let held = crate::engine::take_slot(&reflection_slots_dir(&store), 1, "test-holder")
            .expect("slot");
        let child = Recording::new(Vec::new());
        let reports = run_with(&store, &config, &child, false);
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
        // While the slot is held the run keeps waiting; once it is free, exactly one relaunch is due.
        assert!(!take_slot_wait(&store, &config));
        drop(held);
        assert!(take_slot_wait(&store, &config));
        assert!(!take_slot_wait(&store, &config));
        // The relaunched runner takes the slot and runs the stranded reservation.
        let reports = run_with(&store, &config, &child, false);
        assert_eq!(reports.len(), 1);
        assert!(!take_slot_wait(&store, &config));
    }

    /// Refuses one model the way a provider without a free account does, after a partial edit.
    struct Refuses {
        refused: &'static [&'static str],
        error: &'static str,
        tried: std::sync::Mutex<Vec<String>>,
    }

    impl ReflectionChild for Refuses {
        fn run(&self, launch: &ChildLaunch) -> ChildExit {
            let model = launch
                .args
                .iter()
                .position(|arg| arg == "--model")
                .and_then(|index| launch.args.get(index + 1))
                .expect("a model")
                .clone();
            let refused = self.refused.contains(&model.as_str());
            self.tried.lock().expect("tried").push(model);
            if refused {
                std::fs::create_dir_all(launch.worktree.join("notes")).expect("dir");
                std::fs::write(launch.worktree.join("notes/partial.md"), "partial").expect("edit");
                std::fs::write(&launch.log, self.error).expect("log");
                return ChildExit::Exited { success: false };
            }
            Writes(vec![("notes/ok.md", "---\ndescription: ok\n---\nKept.\n")]).run(launch)
        }
    }

    /// A model its provider refuses for now gives way to the category's next one, whose run is
    /// recorded; any other failure, or a refusal of every model, fails the run.
    #[test]
    fn a_refused_model_gives_way_to_the_next_category_model() {
        const BUSY: &str = "warning\n503: {\"message\":\"no available accounts\"}\n";
        for (refused, error, tried, outcome) in [
            (
                &["acme/a"][..],
                BUSY,
                &["acme/a", "acme/b"][..],
                ReflectionOutcome::Merged,
            ),
            (
                &["acme/a", "acme/b"][..],
                BUSY,
                &["acme/a", "acme/b"][..],
                ReflectionOutcome::Failed,
            ),
            (
                &["acme/a"][..],
                "400: bad request\n",
                &["acme/a"][..],
                ReflectionOutcome::Failed,
            ),
        ] {
            let dir = tempfile::tempdir().expect("dir");
            let store = store(dir.path());
            let view =
                serde_json::json!({"categories": {"quick": {"models": ["acme/a", "acme/b"]}}});
            let config = EngineConfig::for_identity(&view, &store.identity);
            let available = ["acme/a", "acme/b", "big/opus"].map(str::to_owned);
            remember_session_model(&store, Some("big/opus"), &available);
            request_reflection(
                &store,
                &config,
                "s1",
                &entries(),
                None,
                &RunSelection::default(),
            )
            .expect("reserve");
            let child = Refuses {
                refused,
                error,
                tried: std::sync::Mutex::default(),
            };
            let reports = run_with(&store, &config, &child, false);
            assert_eq!(reports.len(), 1);
            assert_eq!(reports[0].outcome, outcome);
            assert_eq!(*child.tried.lock().expect("tried"), tried);
            let record = newest_record(&store).expect("record");
            assert_eq!(Some(record.model.as_str()), tried.last().copied());
            assert!(!store.paths.repo.join("notes/partial.md").exists());
            assert!(branches(&store).trim().is_empty());
        }
    }

    /// Given no category configuration and a session with credentials for a built-in fast model,
    /// when a lane child picks its model, then it runs on that fast model, not the session model.
    #[test]
    fn a_lane_child_resolves_the_built_in_quick_lane_before_the_session_model() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let config = EngineConfig::default();
        let fast = config
            .category_candidates("quick")
            .last()
            .cloned()
            .expect("the quick category has fast candidates");
        remember_session_model(
            &store,
            Some("big/opus"),
            &[fast.clone(), "big/opus".to_owned()],
        );
        assert_eq!(child_model(&store, &config), Some(fast));
        // No credentialed category model: the recorded session model.
        remember_session_model(&store, Some("big/opus"), &["big/opus".to_owned()]);
        assert_eq!(child_model(&store, &config).as_deref(), Some("big/opus"));
    }

    #[test]
    fn a_configured_category_model_comes_first_for_a_lane_child() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let view = serde_json::json!({"categories": {"quick": {"model": "acme/small"}}});
        let config = EngineConfig::for_identity(&view, &store.identity);
        let mut available = config.category_candidates("quick");
        available.push("big/opus".to_owned());
        remember_session_model(&store, Some("big/opus"), &available);
        assert_eq!(child_model(&store, &config).as_deref(), Some("acme/small"));
        // A record from before credentials were recorded trusts only the configured model.
        std::fs::write(
            store.paths.reflection.join("lane.json"),
            r#"{"model": "big/opus"}"#,
        )
        .expect("old record");
        assert_eq!(child_model(&store, &config).as_deref(), Some("acme/small"));
        let unconfigured = EngineConfig::default();
        assert_eq!(
            child_model(&store, &unconfigured).as_deref(),
            Some("big/opus")
        );
    }

    fn write_synthetic_session(dir: &Path, file_name: &str, id: &str, turns: usize) -> PathBuf {
        let mut lines = vec![
            serde_json::json!({"type": "session", "version": 3, "id": id, "timestamp": "2025-01-01T00:00:00.000Z"})
                .to_string(),
        ];
        for i in 0..turns {
            lines.push(
                serde_json::json!({
                    "type": "message",
                    "id": format!("u{i}"),
                    "timestamp": "2025-01-01T00:00:01.000Z",
                    "message": {"role": "user", "content": [{"type": "text", "text": format!("user turn {i}")}]}
                })
                .to_string(),
            );
            lines.push(
                serde_json::json!({
                    "type": "message",
                    "id": format!("a{i}"),
                    "timestamp": "2025-01-01T00:00:02.000Z",
                    "message": {"role": "assistant", "content": [{"type": "text", "text": format!("assistant reply {i}")}]}
                })
                .to_string(),
            );
        }
        let path = dir.join(file_name);
        std::fs::write(&path, format!("{}\n", lines.join("\n"))).expect("write session");
        path
    }

    fn mark_reflected_journal(
        store: &MemoryStore,
        id: &str,
        last_msg: &str,
        steps: usize,
        stamp: Option<SessionFileStamp>,
    ) {
        let mut state = initial_reflection_state();
        state.reflected_through_message_id = Some(last_msg.to_owned());
        state.unreflected_bytes = Some(0);
        state.total_completed_steps = steps;
        state.reflected_completed_steps = steps;
        state.steps_since_last_successful_reflection = 0;
        state.last_reflection_succeeded_at = Some("2025-01-02T00:00:00.000Z".to_owned());
        state.session_file_stamp = stamp;
        write_journal_state(store, id, &state);
    }

    fn set_mtime(path: &Path, secs: u64, nanos: u32) {
        let when = std::time::UNIX_EPOCH + Duration::new(secs, nanos);
        std::fs::File::options()
            .write(true)
            .open(path)
            .expect("open for mtime")
            .set_modified(when)
            .expect("set_modified");
    }

    #[test]
    fn newest_unreflected_skips_reading_unchanged_reflected_sessions() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let sessions = dir.path().join("sessions");
        std::fs::create_dir_all(&sessions).expect("sessions");
        for i in 0..40 {
            let id = format!("sess-{i:04}");
            let path = write_synthetic_session(
                &sessions,
                &format!("2025-01-01T00-00-00-000Z_{id}.jsonl"),
                &id,
                3,
            );
            let stamp = file_stamp(&path);
            mark_reflected_journal(&store, &id, "a2", 3, stamp);
        }

        // First scan populates the clean index from journal stamps without reading any .jsonl.
        NEWEST_UNREFLECTED_SESSION_READS.with(|c| c.set(0));
        let first = newest_unreflected(&store, Some(&sessions), "current", 4, 150_000);
        assert!(first.is_empty());
        assert_eq!(NEWEST_UNREFLECTED_SESSION_READS.with(|c| c.get()), 0);

        // Second scan hits the clean index without reading any .jsonl.
        NEWEST_UNREFLECTED_SESSION_READS.with(|c| c.set(0));
        let second = newest_unreflected(&store, Some(&sessions), "current", 4, 150_000);
        assert!(second.is_empty());
        assert_eq!(NEWEST_UNREFLECTED_SESSION_READS.with(|c| c.get()), 0);
    }

    #[test]
    fn newest_unreflected_never_skips_same_second_clock_jump_sync_or_unsure_sessions() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let sessions = dir.path().join("sessions");
        std::fs::create_dir_all(&sessions).expect("sessions");

        // 1. Same-second modification (same mtime_secs, different length).
        let p_same_sec = write_synthetic_session(
            &sessions,
            "2025-01-01T00-00-00-000Z_s-same.jsonl",
            "s-same",
            1,
        );
        set_mtime(&p_same_sec, 1_735_689_600, 123_000_000);
        let stamp_same = file_stamp(&p_same_sec);
        mark_reflected_journal(&store, "s-same", "a0", 1, stamp_same);
        // Prime clean index while unchanged.
        assert!(newest_unreflected(&store, Some(&sessions), "current", 10, 150_000).is_empty());
        // Now append a turn and keep the exact same mtime (coarse 1s filesystem / same second).
        write_synthetic_session(
            &sessions,
            "2025-01-01T00-00-00-000Z_s-same.jsonl",
            "s-same",
            2,
        );
        set_mtime(&p_same_sec, 1_735_689_600, 123_000_000);

        // 2. Clock jumped backwards (new mtime earlier than journal and recorded mtime, even if length equal).
        let p_clock = write_synthetic_session(
            &sessions,
            "2025-01-01T00-00-00-000Z_s-clock.jsonl",
            "s-clock",
            1,
        );
        set_mtime(&p_clock, 1_735_689_700, 0);
        let stamp_clock = file_stamp(&p_clock);
        mark_reflected_journal(&store, "s-clock", "a0", 1, stamp_clock);
        set_mtime(&journal_path(&store, "s-clock"), 1_735_689_800, 0);
        // Rewrite with new turn and set mtime far earlier than both recorded and journal mtime.
        write_synthetic_session(
            &sessions,
            "2025-01-01T00-00-00-000Z_s-clock.jsonl",
            "s-clock",
            2,
        );
        set_mtime(&p_clock, 1_700_000_000, 0);

        // 3. Sync tool copied journal later (journal mtime > session mtime), but session changed.
        let p_sync = write_synthetic_session(
            &sessions,
            "2025-01-01T00-00-00-000Z_s-sync.jsonl",
            "s-sync",
            1,
        );
        set_mtime(&p_sync, 1_735_689_600, 0);
        let stamp_sync = file_stamp(&p_sync);
        mark_reflected_journal(&store, "s-sync", "a0", 1, stamp_sync);
        // Session modified, then sync tool touches journal to a newer mtime.
        write_synthetic_session(
            &sessions,
            "2025-01-01T00-00-00-000Z_s-sync.jsonl",
            "s-sync",
            2,
        );
        set_mtime(&p_sync, 1_735_689_605, 0);
        set_mtime(&journal_path(&store, "s-sync"), 1_735_699_999, 0);

        // 4. Legacy / unsure journal (no session_file_stamp recorded), even if journal is newer.
        let p_unsure = write_synthetic_session(
            &sessions,
            "2025-01-01T00-00-00-000Z_s-unsure.jsonl",
            "s-unsure",
            2,
        );
        set_mtime(&p_unsure, 1_735_689_600, 0);
        mark_reflected_journal(&store, "s-unsure", "a0", 1, None);
        set_mtime(&journal_path(&store, "s-unsure"), 1_735_699_999, 0);

        // 5. Journal edited/reset while session file itself stayed unchanged (clean index must invalidate).
        let p_jedit = write_synthetic_session(
            &sessions,
            "2025-01-01T00-00-00-000Z_s-jedit.jsonl",
            "s-jedit",
            2,
        );
        set_mtime(&p_jedit, 1_735_689_610, 0);
        let stamp_jedit = file_stamp(&p_jedit);
        mark_reflected_journal(&store, "s-jedit", "a1", 2, stamp_jedit);
        // Prime clean index for s-jedit.
        let _ = newest_unreflected(&store, Some(&sessions), "current", 1, 150_000);
        // Now roll back the journal cursor while leaving p_jedit untouched.
        mark_reflected_journal(&store, "s-jedit", "a0", 1, None);
        set_mtime(&journal_path(&store, "s-jedit"), 1_735_700_000, 0);

        let found = newest_unreflected(&store, Some(&sessions), "current", 10, 150_000);
        let ids: BTreeSet<String> = found.into_iter().map(|c| c.conversation_id).collect();
        for expected in ["s-same", "s-clock", "s-sync", "s-unsure", "s-jedit"] {
            assert!(
                ids.contains(expected),
                "modified or unsure session {expected} must never be skipped; got {ids:?}"
            );
        }
    }

    #[test]
    fn newest_record_skips_old_completions_and_keeps_clock_skew_window() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let completions = store.paths.reflection.join("completions");
        std::fs::create_dir_all(&completions).expect("completions");
        for i in 0..30 {
            let rec = RunRecord {
                schema_version: 1,
                run_id: format!("old-{i:04}"),
                identity: store.identity.clone(),
                category: "quick".to_owned(),
                model: "m".to_owned(),
                conversation_ids: vec!["s".to_owned()],
                trigger: ReflectionTrigger::Dream,
                origin: Some(DreamOrigin::Idle),
                outcome: ReflectionOutcome::Merged,
                started_at: "2025-01-01T00:00:00.000Z".to_owned(),
                finished_at: format!("2025-01-01T00:00:{i:02}.000Z"),
                duration_ms: 100,
                files_changed: 0,
                consecutive_failures: 0,
                sandboxed: false,
                detail: None,
            };
            let path = completions.join(format!("{}.json", rec.run_id));
            std::fs::write(&path, rec.render().expect("render")).expect("write");
            set_mtime(&path, 1_735_689_600 + i as u64, 0);
        }
        // Two recent records within 30s of each other where the slightly earlier mtime has a newer finished_at.
        let skew_a = RunRecord {
            schema_version: 1,
            run_id: "recent-newer-iso".to_owned(),
            identity: store.identity.clone(),
            category: "quick".to_owned(),
            model: "m".to_owned(),
            conversation_ids: vec!["s".to_owned()],
            trigger: ReflectionTrigger::Dream,
            origin: Some(DreamOrigin::Idle),
            outcome: ReflectionOutcome::Failed,
            started_at: "2026-01-01T00:00:00.000Z".to_owned(),
            finished_at: "2026-01-01T00:00:30.000Z".to_owned(),
            duration_ms: 100,
            files_changed: 0,
            consecutive_failures: 2,
            sandboxed: false,
            detail: None,
        };
        let skew_b = RunRecord {
            run_id: "recent-newer-mtime".to_owned(),
            finished_at: "2026-01-01T00:00:10.000Z".to_owned(),
            consecutive_failures: 1,
            ..skew_a.clone()
        };
        let path_a = completions.join("recent-newer-iso.json");
        let path_b = completions.join("recent-newer-mtime.json");
        std::fs::write(&path_a, skew_a.render().expect("render")).expect("write");
        std::fs::write(&path_b, skew_b.render().expect("render")).expect("write");
        set_mtime(&path_a, 1_767_225_600, 0);
        set_mtime(&path_b, 1_767_225_620, 0);

        NEWEST_RECORD_FILE_READS.with(|c| c.set(0));
        let fast = newest_record(&store).expect("newest");
        let reads = NEWEST_RECORD_FILE_READS.with(|c| c.get());
        let full = newest_record_full_scan(&store).expect("full");
        assert_eq!(fast, full);
        assert_eq!(fast.run_id, "recent-newer-iso");
        assert_eq!(reads, 2, "only files within skew window should be opened");
    }

    #[test]
    fn benchmark_newest_unreflected_before_and_after() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let sessions = dir.path().join("sessions");
        std::fs::create_dir_all(&sessions).expect("sessions");
        for i in 0..200 {
            let id = format!("bench-{i:04}");
            let path = write_synthetic_session(
                &sessions,
                &format!("2025-01-01T00-00-00-000Z_{id}.jsonl"),
                &id,
                5,
            );
            let stamp = file_stamp(&path);
            mark_reflected_journal(&store, &id, "a4", 5, stamp);
        }
        // Prime clean index once.
        let _ = newest_unreflected(&store, Some(&sessions), "current", 4, 150_000);

        let t0 = Instant::now();
        let before = newest_unreflected_full_scan(&store, Some(&sessions), "current", 4, 150_000);
        let before_elapsed = t0.elapsed();

        NEWEST_UNREFLECTED_SESSION_READS.with(|c| c.set(0));
        let t1 = Instant::now();
        let after = newest_unreflected(&store, Some(&sessions), "current", 4, 150_000);
        let after_elapsed = t1.elapsed();
        let reads = NEWEST_UNREFLECTED_SESSION_READS.with(|c| c.get());

        assert_eq!(before, after);
        assert_eq!(reads, 0);
        assert!(
            after_elapsed < before_elapsed,
            "indexed scan ({after_elapsed:?}) should beat full scan ({before_elapsed:?})"
        );
    }
}
