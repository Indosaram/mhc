//! State store for one session: revision records are the source of truth, `goals.json`,
//! `ledger.jsonl` and `brief.md` are materialized views, and every mutation holds an exclusive
//! OS lock for its read-modify-publish cycle.

use crate::error::{UlwError, UlwResult};
use crate::model::{LedgerEntry, Plan, RevisionRecord};
use crate::scope::existing_session_ids;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long a mutation waits for the lock (interface fact).
pub const LOCK_WAIT: Duration = Duration::from_secs(10);
/// Lease written into `.state.lock` (interface fact).
pub const LOCK_LEASE_MS: i64 = 30_000;
const LOCK_RETRY: Duration = Duration::from_millis(20);

/// Paths of one session's state, rooted at the repo root (the cwd).
#[derive(Debug, Clone)]
pub struct SessionPaths {
    pub repo_root: PathBuf,
    pub sid: String,
}

impl SessionPaths {
    pub fn new(repo_root: &Path, sid: &str) -> Self {
        Self {
            repo_root: repo_root.to_path_buf(),
            sid: sid.to_owned(),
        }
    }

    pub fn rel_dir(&self) -> String {
        format!(".omo/ulw-loop/{}", self.sid)
    }

    pub fn dir(&self) -> PathBuf {
        self.repo_root.join(".omo").join("ulw-loop").join(&self.sid)
    }

    pub fn goals(&self) -> PathBuf {
        self.dir().join("goals.json")
    }

    pub fn ledger(&self) -> PathBuf {
        self.dir().join("ledger.jsonl")
    }

    pub fn brief(&self) -> PathBuf {
        self.dir().join("brief.md")
    }

    pub fn revisions(&self) -> PathBuf {
        self.dir().join("revisions")
    }

    pub fn tmp(&self) -> PathBuf {
        self.dir().join("tmp")
    }

    pub fn lock_record(&self) -> PathBuf {
        self.dir().join(".state.lock")
    }

    pub fn lock_guard(&self) -> PathBuf {
        self.dir().join(".state.lock.guard")
    }
}

/// A plan together with the merged, visible ledger.
#[derive(Debug, Clone)]
pub struct State {
    pub plan: Plan,
    pub ledger: Vec<LedgerEntry>,
}

fn is_plan_value(value: &Value) -> bool {
    value.get("version").and_then(Value::as_u64) == Some(1)
        && value.get("goals").is_some_and(Value::is_array)
}

/// Valid revision records, oldest first.
fn read_records(paths: &SessionPaths) -> Vec<RevisionRecord> {
    let Ok(entries) = fs::read_dir(paths.revisions()) else {
        return Vec::new();
    };
    let mut numbered: Vec<(u64, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                return None;
            }
            let stem = path.file_stem()?.to_str()?.to_owned();
            if stem.len() < 8 || !stem.chars().all(|ch| ch.is_ascii_digit()) {
                return None;
            }
            Some((stem.parse().ok()?, path))
        })
        .collect();
    numbered.sort_by_key(|(number, _)| *number);
    numbered
        .into_iter()
        .filter_map(|(_, path)| {
            let value: Value = serde_json::from_str(&fs::read_to_string(path).ok()?).ok()?;
            if value.get("version").and_then(Value::as_u64) != Some(1)
                || !value.get("plan").is_some_and(is_plan_value)
            {
                return None;
            }
            serde_json::from_value::<RevisionRecord>(value).ok()
        })
        .collect()
}

/// Highest revision number published so far, valid or not.
pub fn highest_revision_number(paths: &SessionPaths) -> u64 {
    fs::read_dir(paths.revisions())
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .filter_map(|entry| {
                    let name = entry.file_name().into_string().ok()?;
                    let stem = name.strip_suffix(".json")?;
                    if stem.len() < 8 || !stem.chars().all(|ch| ch.is_ascii_digit()) {
                        return None;
                    }
                    stem.parse::<u64>().ok()
                })
                .max()
                .unwrap_or(0)
        })
        .unwrap_or(0)
}

fn read_legacy_ledger(paths: &SessionPaths) -> Vec<LedgerEntry> {
    let Ok(text) = fs::read_to_string(paths.ledger()) else {
        return Vec::new();
    };
    let mut highest = 0;
    let mut entries = Vec::new();
    for (index, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(mut entry) = serde_json::from_str::<LedgerEntry>(line) else {
            continue;
        };
        if entry.id.is_none() {
            entry.id = Some(format!("legacy-{}", index + 1));
        }
        match entry.revision {
            Some(revision) => highest = highest.max(revision),
            None => entry.revision = Some(highest),
        }
        entries.push(entry);
    }
    entries
}

fn merge_ledger(
    legacy: Vec<LedgerEntry>,
    records: &[RevisionRecord],
    reset: Option<u64>,
) -> Vec<LedgerEntry> {
    let mut from_records: Vec<LedgerEntry> = Vec::new();
    for record in records {
        for (index, entry) in record.ledger.iter().enumerate() {
            let mut entry = entry.clone();
            entry.revision = Some(record.revision);
            entry.id = Some(format!("{}-{index}", record.revision));
            from_records.push(entry);
        }
    }
    let record_ids: HashSet<String> = from_records.iter().filter_map(|e| e.id.clone()).collect();
    let mut merged: Vec<LedgerEntry> = legacy
        .into_iter()
        .filter(|entry| entry.id.as_ref().is_none_or(|id| !record_ids.contains(id)))
        .chain(from_records)
        .filter(|entry| entry.revision.unwrap_or(0) >= reset.unwrap_or(0))
        .collect();
    merged.sort_by_key(|entry| (entry.revision.unwrap_or(0), entry.sequence()));
    merged
}

enum Cached {
    Missing,
    Invalid,
    Plan(Box<Plan>),
}

fn read_cached_plan(paths: &SessionPaths) -> UlwResult<Cached> {
    let text = match fs::read_to_string(paths.goals()) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Cached::Missing),
        Err(error) => return Err(UlwError::io(&paths.goals(), &error)),
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return Ok(Cached::Invalid);
    };
    if !value.is_object() || !value.get("goals").is_some_and(Value::is_array) {
        return Ok(Cached::Invalid);
    }
    if value.get("version").and_then(Value::as_u64) != Some(1) {
        return Ok(Cached::Invalid);
    }
    Ok(serde_json::from_value::<Plan>(value)
        .map_or(Cached::Invalid, |plan| Cached::Plan(Box::new(plan))))
}

fn write_if_changed(paths: &SessionPaths, target: &Path, bytes: &[u8]) -> UlwResult<()> {
    if fs::read(target).is_ok_and(|current| current == bytes) {
        return Ok(());
    }
    let tmp_dir = paths.tmp();
    fs::create_dir_all(&tmp_dir).map_err(|error| UlwError::io(&tmp_dir, &error))?;
    let tmp = tmp_dir.join(format!(
        "{}-{}.view",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    fs::write(&tmp, bytes).map_err(|error| UlwError::io(&tmp, &error))?;
    fs::rename(&tmp, target).map_err(|error| {
        let _ = fs::remove_file(&tmp);
        UlwError::io(target, &error)
    })
}

fn pretty(value: &impl serde::Serialize) -> UlwResult<String> {
    serde_json::to_string_pretty(value).map_err(|error| UlwError::serialize(&error))
}

/// Rewrites the three views from a plan and ledger, touching only files whose bytes differ.
fn materialize(paths: &SessionPaths, plan: &Plan, ledger: &[LedgerEntry]) -> UlwResult<()> {
    let goals = format!("{}\n", pretty(plan)?);
    let mut lines = String::new();
    for entry in ledger {
        lines.push_str(&serde_json::to_string(entry).map_err(|error| UlwError::serialize(&error))?);
        lines.push('\n');
    }
    let mut brief = plan.brief.clone();
    if !brief.ends_with('\n') {
        brief.push('\n');
    }
    write_if_changed(paths, &paths.goals(), goals.as_bytes())?;
    write_if_changed(paths, &paths.ledger(), lines.as_bytes())?;
    write_if_changed(paths, &paths.brief(), brief.as_bytes())
}

/// Picks the plan a read uses from the cached view and the newest record; the flag says whether
/// it came from the record (so the views are stale). `Ok(None)` when no plan exists at all.
fn select_plan(
    paths: &SessionPaths,
    newest: Option<&RevisionRecord>,
) -> UlwResult<Option<(Plan, bool)>> {
    let cached = read_cached_plan(paths)?;
    let (plan, from_record) = match (cached, newest) {
        (Cached::Plan(cached), Some(record)) => {
            let cached_revision = cached.revision.unwrap_or(0);
            if cached.revision.is_some() && cached_revision > record.revision {
                (*cached, false)
            } else if (cached.revision.is_none() || cached_revision == record.revision)
                && cached
                    .goals
                    .iter()
                    .any(|story| record.plan.story(&story.id).is_none())
            {
                let mut cached = *cached;
                cached.revision = Some(record.revision);
                (cached, false)
            } else {
                (record.plan.clone(), true)
            }
        }
        (Cached::Plan(cached), None) => (*cached, false),
        (_, Some(record)) => (record.plan.clone(), true),
        (Cached::Invalid, None) => {
            return Err(UlwError::new(
                "ULW_LOOP_PLAN_INVALID",
                format!(
                    "{}/goals.json is not a version 1 ulw-loop plan",
                    paths.rel_dir()
                ),
            ));
        }
        (Cached::Missing, None) => return Ok(None),
    };
    if plan.version != 1 {
        return Err(UlwError::new(
            "ULW_LOOP_PLAN_INVALID",
            format!(
                "unsupported plan version {} in {}",
                plan.version,
                paths.rel_dir()
            ),
        ));
    }
    Ok(Some((plan, from_record)))
}

/// Reads the session state. `Ok(None)` when no plan exists at all; `ULW_LOOP_PLAN_INVALID` when
/// `goals.json` is present but is not a v1 plan and no revision rescues it.
pub fn load(paths: &SessionPaths) -> UlwResult<Option<State>> {
    let records = read_records(paths);
    let Some((plan, from_record)) = select_plan(paths, records.last())? else {
        return Ok(None);
    };
    let ledger = merge_ledger(
        read_legacy_ledger(paths),
        &records,
        plan.ledger_reset_revision,
    );
    if from_record {
        materialize(paths, &plan, &ledger)?;
    }
    Ok(Some(State { plan, ledger }))
}

/// The plan [`load`] would use, read without the lock and without refreshing the materialized
/// views or merging the ledger. Session hooks use it: they observe the plan and never write.
pub fn peek_plan(paths: &SessionPaths) -> UlwResult<Option<Plan>> {
    let records = read_records(paths);
    Ok(select_plan(paths, records.last())?.map(|(plan, _)| plan))
}

/// Like [`load`], but a missing plan is `ULW_LOOP_PLAN_MISSING` with recovery advice.
pub fn require(paths: &SessionPaths) -> UlwResult<State> {
    if let Some(state) = load(paths)? {
        return Ok(state);
    }
    let existing: Vec<String> = existing_session_ids(&paths.repo_root)
        .into_iter()
        .filter(|id| *id != paths.sid)
        .collect();
    let mut message = format!(
        "no ulw-loop plan at {}/goals.json. Create one with: mhc ulw-loop create-goals \
         --session-id {} --brief \"<brief>\" --json",
        paths.rel_dir(),
        paths.sid
    );
    if !existing.is_empty() {
        message.push_str(&format!(
            " Other sessions with state: {}.",
            existing.join(", ")
        ));
    }
    let mut error = UlwError::new("ULW_LOOP_PLAN_MISSING", message);
    if !existing.is_empty() {
        error = error.with_details(json!({ "existingSessionIds": existing }));
    }
    Err(error)
}

/// Publishes one revision: the plan (stamped with the next revision) and the new ledger entries.
/// Returns the published plan and the entries with their `revision`/`id` assigned.
pub fn publish(
    paths: &SessionPaths,
    previous_ledger: &[LedgerEntry],
    mut plan: Plan,
    mut entries: Vec<LedgerEntry>,
) -> UlwResult<(Plan, Vec<LedgerEntry>)> {
    let next = plan.revision.unwrap_or(0) + 1;
    let reset = plan.ledger_reset_revision.unwrap_or(0);
    let visible: Vec<&LedgerEntry> = previous_ledger
        .iter()
        .filter(|entry| entry.revision.unwrap_or(0) >= reset)
        .chain(entries.iter())
        .collect();
    let mut missing: Vec<String> = Vec::new();
    for entry in &visible {
        if entry.kind == "goal_added"
            && let Some(goal_id) = &entry.goal_id
            && plan.story(goal_id).is_none()
            && !missing.contains(goal_id)
        {
            missing.push(goal_id.clone());
        }
    }
    if !missing.is_empty() {
        return Err(UlwError::new(
            "ULW_LOOP_PROJECTION_TRUNCATED",
            format!(
                "the ledger records added stories that the plan no longer contains ({}); refusing \
                 to publish a truncated plan",
                missing.join(", ")
            ),
        )
        .with_details(json!({ "missingGoalIds": missing })));
    }
    plan.revision = Some(next);
    for (index, entry) in entries.iter_mut().enumerate() {
        entry.revision = Some(next);
        entry.id = Some(format!("{next}-{index}"));
    }
    let record = RevisionRecord {
        version: 1,
        revision: next,
        plan: plan.clone(),
        ledger: entries.clone(),
    };
    let bytes = format!("{}\n", pretty(&record)?);
    let revisions = paths.revisions();
    let tmp_dir = paths.tmp();
    fs::create_dir_all(&revisions).map_err(|error| UlwError::io(&revisions, &error))?;
    fs::create_dir_all(&tmp_dir).map_err(|error| UlwError::io(&tmp_dir, &error))?;
    let tmp = tmp_dir.join(format!(
        "{}-{}.json",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    fs::write(&tmp, bytes).map_err(|error| UlwError::io(&tmp, &error))?;
    let target = revisions.join(format!("{next:08}.json"));
    let linked = fs::hard_link(&tmp, &target);
    let _ = fs::remove_file(&tmp);
    match linked {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            return Err(UlwError::new(
                "ULW_LOOP_PUBLISH_CONFLICT",
                format!("revision {} was already published", target.display()),
            ));
        }
        Err(error) if error.kind() == ErrorKind::Unsupported => {
            return Err(UlwError::new(
                "ULW_LOOP_PUBLISH_UNSUPPORTED_FS",
                format!(
                    "the filesystem holding {} does not support hard links: {error}",
                    revisions.display()
                ),
            ));
        }
        Err(error) => return Err(UlwError::io(&target, &error)),
    }
    let mut ledger: Vec<LedgerEntry> = previous_ledger
        .iter()
        .filter(|entry| entry.revision.unwrap_or(0) >= reset)
        .cloned()
        .collect();
    ledger.extend(entries.iter().cloned());
    materialize(paths, &plan, &ledger)?;
    crate::evidence_ignore::ensure_evidence_ignored_or_warn(&paths.repo_root);
    Ok((plan, entries))
}

/// The exclusive mutation lock; dropping it removes our lock record and releases the guard.
pub struct StateLock {
    guard: File,
    record: PathBuf,
    token: String,
}

impl Drop for StateLock {
    fn drop(&mut self) {
        let ours = fs::read_to_string(&self.record)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|value| {
                value
                    .get("token")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .is_some_and(|token| token == self.token);
        if ours {
            let _ = fs::remove_file(&self.record);
        }
        let _ = self.guard.unlock();
    }
}

/// Takes the session lock, waiting at most `wait`.
pub fn acquire_lock(paths: &SessionPaths, wait: Duration) -> UlwResult<StateLock> {
    let dir = paths.dir();
    fs::create_dir_all(&dir).map_err(|error| UlwError::io(&dir, &error))?;
    let guard_path = paths.lock_guard();
    let lock_error = |detail: String| {
        UlwError::new(
            "ULW_LOOP_LOCK_ERROR",
            format!("could not lock {}: {detail}", guard_path.display()),
        )
    };
    let guard = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&guard_path)
        .map_err(|error| lock_error(error.to_string()))?;
    let deadline = Instant::now() + wait;
    loop {
        match guard.try_lock() {
            Ok(()) => break,
            Err(fs::TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return Err(UlwError::new(
                        "ULW_LOOP_LOCK_TIMEOUT",
                        format!(
                            "another ulw-loop command holds {}; gave up after {} ms",
                            paths.lock_record().display(),
                            wait.as_millis()
                        ),
                    ));
                }
                std::thread::sleep(
                    LOCK_RETRY.min(deadline.saturating_duration_since(Instant::now())),
                );
            }
            Err(fs::TryLockError::Error(error)) => return Err(lock_error(error.to_string())),
        }
    }
    let token = uuid::Uuid::new_v4().to_string();
    let record = json!({
        "pid": std::process::id(),
        "createdAt": crate::model::now_rfc3339(),
        "token": token,
        "leaseUntil": chrono::Utc::now().timestamp_millis() + LOCK_LEASE_MS,
    });
    let record_path = paths.lock_record();
    let lock = StateLock {
        guard,
        record: record_path.clone(),
        token,
    };
    fs::write(&record_path, format!("{record}\n"))
        .map_err(|error| UlwError::io(&record_path, &error))?;
    Ok(lock)
}

/// A published mutation: the new plan, the entries it appended (with `revision` and `id`
/// assigned) and whatever the edit returned.
pub struct Mutation<T> {
    pub plan: Plan,
    pub entries: Vec<LedgerEntry>,
    pub value: T,
}

/// Runs `edit` on the newest plan under the exclusive lock and publishes one revision for the
/// entries it returns. An edit that returns no entries publishes nothing. A missing plan fails
/// before the lock is taken, so no session directory is created for it.
pub fn mutate<T>(
    paths: &SessionPaths,
    wait: Duration,
    edit: impl FnOnce(&mut Plan, &[LedgerEntry]) -> UlwResult<(T, Vec<LedgerEntry>)>,
) -> UlwResult<Mutation<T>> {
    require(paths)?;
    let _lock = acquire_lock(paths, wait)?;
    let state = require(paths)?;
    let mut plan = state.plan.clone();
    let (value, entries) = edit(&mut plan, &state.ledger)?;
    if entries.is_empty() {
        return Ok(Mutation {
            plan: state.plan,
            entries,
            value,
        });
    }
    let (plan, entries) = publish(paths, &state.ledger, plan, entries)?;
    Ok(Mutation {
        plan,
        entries,
        value,
    })
}
