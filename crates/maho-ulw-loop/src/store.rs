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

/// Minimal projection used only when `Plan.goals` deserializes empty, to distinguish an explicit
/// `"goals": []` array from a missing `"goals"` key (which `#[serde(default)]` would otherwise
/// accept, whereas the original `Value` check required `"goals"` to be present as an array).
#[derive(serde::Deserialize)]
struct PlanGoalsPresent {
    #[allow(dead_code)]
    goals: serde::de::IgnoredAny,
}

#[derive(serde::Deserialize)]
struct RecordPlanGoalsPresent {
    #[allow(dead_code)]
    plan: PlanGoalsPresent,
}

// PERF-DIVERGENCE(ulw-loop store revision parse): upstream parses every revision file twice
// (`serde_json::Value` then `serde_json::from_value::<RevisionRecord>`). Single-pass
// `from_slice::<RevisionRecord>` plus version checks avoids building an intermediate `Value` tree;
// when `plan.goals` is empty, a zero-allocation presence probe still rejects plans that omitted
// `"goals"` so validation semantics match 100%.
fn parse_revision_record(path: &Path) -> Option<RevisionRecord> {
    let bytes = fs::read(path).ok()?;
    let record: RevisionRecord = serde_json::from_slice(&bytes).ok()?;
    if record.version != 1 || record.plan.version != 1 {
        return None;
    }
    if record.plan.goals.is_empty()
        && serde_json::from_slice::<RecordPlanGoalsPresent>(&bytes).is_err()
    {
        return None;
    }
    Some(record)
}

fn collect_revision_paths(paths: &SessionPaths) -> Vec<(u64, PathBuf)> {
    let Ok(entries) = fs::read_dir(paths.revisions()) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_str()?;
            let stem = name.strip_suffix(".json")?;
            if stem.len() < 8 || !stem.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Some((stem.parse().ok()?, entry.path()))
        })
        .collect()
}

/// Valid revision records, oldest first.
fn read_records(paths: &SessionPaths) -> Vec<RevisionRecord> {
    let mut numbered = collect_revision_paths(paths);
    numbered.sort_by_key(|(number, _)| *number);
    numbered
        .into_iter()
        .filter_map(|(_, path)| parse_revision_record(&path))
        .collect()
}

// PERF-DIVERGENCE(ulw-loop store peek_plan): upstream `peek_plan` calls `read_records`, reading
// and parsing every historical revision file in `revisions/` only to take `.last()`. Scanning
// filenames, sorting descending by revision number, and returning the first valid v1 record turns
// O(R) file reads and JSON parses into O(1) in the normal case while preserving identical fallback
// to the highest valid older revision when the newest file(s) are corrupt or wrong version.
/// Highest-numbered valid v1 revision record, skipping corrupt or incompatible newest files.
fn read_latest_record(paths: &SessionPaths) -> Option<RevisionRecord> {
    let mut numbered = collect_revision_paths(paths);
    numbered.sort_by_key(|(number, _)| std::cmp::Reverse(*number));
    numbered
        .into_iter()
        .find_map(|(_, path)| parse_revision_record(&path))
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
    let latest = read_latest_record(paths);
    Ok(select_plan(paths, latest.as_ref())?.map(|(plan, _)| plan))
}

fn missing_plan_error(paths: &SessionPaths) -> UlwError {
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
    error
}

/// Like [`load`], but a missing plan is `ULW_LOOP_PLAN_MISSING` with recovery advice.
pub fn require(paths: &SessionPaths) -> UlwResult<State> {
    if let Some(state) = load(paths)? {
        return Ok(state);
    }
    Err(missing_plan_error(paths))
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
        "leaseUntil": jiff::Timestamp::now().as_millisecond() + LOCK_LEASE_MS,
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
    // PERF-DIVERGENCE(ulw-loop store mutate): pre-lock existence check only needs to confirm a
    // valid plan exists before creating the session directory or taking the lock; using
    // `peek_plan` avoids reading and merging all R revisions twice on every mutation.
    if peek_plan(paths)?.is_none() {
        return Err(missing_plan_error(paths));
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Criterion, Story};
    use tempfile::TempDir;

    fn sample_plan(revision: u64, story_count: usize) -> Plan {
        let goals = (0..story_count)
            .map(|idx| Story {
                id: format!("story-{idx}"),
                title: format!("Story {idx} at revision {revision}"),
                objective: format!("Complete objective {idx} for revision {revision}"),
                status: if idx == 0 { "in_progress" } else { "pending" }.to_owned(),
                success_criteria: vec![
                    Criterion {
                        id: format!("c-{idx}-1"),
                        scenario: "happy path verification".to_owned(),
                        user_model: "happy".to_owned(),
                        expected_evidence: "cargo test output".to_owned(),
                        status: "pending".to_owned(),
                        ..Criterion::default()
                    },
                    Criterion {
                        id: format!("c-{idx}-2"),
                        scenario: "edge case handling".to_owned(),
                        user_model: "edge".to_owned(),
                        expected_evidence: "unit test log".to_owned(),
                        status: "pending".to_owned(),
                        ..Criterion::default()
                    },
                ],
                ..Story::default()
            })
            .collect();
        Plan {
            version: 1,
            revision: Some(revision),
            brief: format!("Brief for revision {revision}"),
            created_at: "2026-01-01T00:00:00.000Z".to_owned(),
            updated_at: "2026-01-01T00:00:00.000Z".to_owned(),
            goals,
            ..Plan::default()
        }
    }

    fn write_revision(paths: &SessionPaths, revision: u64, story_count: usize) -> UlwResult<()> {
        fs::create_dir_all(paths.revisions()).map_err(|e| UlwError::io(&paths.revisions(), &e))?;
        let record = RevisionRecord {
            version: 1,
            revision,
            plan: sample_plan(revision, story_count),
            ledger: vec![
                LedgerEntry::new("checkpoint", "2026-01-01T00:00:00.000Z")
                    .goal("story-0")
                    .message(format!("rev {revision}")),
            ],
        };
        let target = paths.revisions().join(format!("{revision:08}.json"));
        let bytes = serde_json::to_vec(&record).map_err(|e| UlwError::serialize(&e))?;
        fs::write(&target, bytes).map_err(|e| UlwError::io(&target, &e))
    }

    fn write_raw_revision(paths: &SessionPaths, filename: &str, body: &str) -> UlwResult<()> {
        fs::create_dir_all(paths.revisions()).map_err(|e| UlwError::io(&paths.revisions(), &e))?;
        let target = paths.revisions().join(filename);
        fs::write(&target, body).map_err(|e| UlwError::io(&target, &e))
    }

    #[test]
    fn read_latest_record_empty_and_missing_dir() -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::new()?;
        let paths = SessionPaths::new(dir.path(), "sess-empty");

        // Missing revisions directory
        assert_eq!(read_latest_record(&paths), None);
        assert_eq!(read_records(&paths).last().cloned(), None);
        assert_eq!(peek_plan(&paths)?, None);

        // Existing but empty revisions directory
        fs::create_dir_all(paths.revisions())?;
        assert_eq!(read_latest_record(&paths), None);
        assert_eq!(read_records(&paths).last().cloned(), None);
        assert_eq!(peek_plan(&paths)?, None);
        Ok(())
    }

    #[test]
    fn read_latest_record_single_revision() -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::new()?;
        let paths = SessionPaths::new(dir.path(), "sess-single");
        write_revision(&paths, 1, 2)?;

        let expected = read_records(&paths).last().cloned();
        let actual = read_latest_record(&paths);
        assert!(actual.is_some());
        assert_eq!(actual, expected);
        assert_eq!(actual.as_ref().map(|r| r.revision), Some(1));

        let peeked = peek_plan(&paths)?;
        assert_eq!(peeked.as_ref().and_then(|p| p.revision), Some(1));
        assert_eq!(peeked, expected.map(|r| r.plan));
        Ok(())
    }

    #[test]
    fn read_latest_record_thousand_revisions() -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::new()?;
        let paths = SessionPaths::new(dir.path(), "sess-1k");
        for rev in 1..=1_000 {
            write_revision(&paths, rev, 1)?;
        }

        let expected = read_records(&paths).last().cloned();
        let actual = read_latest_record(&paths);
        assert_eq!(actual, expected);
        assert_eq!(actual.as_ref().map(|r| r.revision), Some(1_000));

        let peeked = peek_plan(&paths)?;
        assert_eq!(peeked.as_ref().and_then(|p| p.revision), Some(1_000));
        assert_eq!(peeked, expected.map(|r| r.plan));
        Ok(())
    }

    #[test]
    fn read_latest_record_falls_back_past_corrupt_wrong_version_and_non_plan_newest()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::new()?;
        let paths = SessionPaths::new(dir.path(), "sess-fallback");
        for rev in 1..=5 {
            write_revision(&paths, rev, 2)?;
        }
        // Newest 5 revisions are all invalid in distinct ways:
        // rev 6: truncated/corrupt JSON
        write_raw_revision(
            &paths,
            "00000006.json",
            "{\"version\":1,\"revision\":6,\"plan\":",
        )?;
        // rev 7: wrong top-level version=2
        write_raw_revision(
            &paths,
            "00000007.json",
            r#"{"version":2,"revision":7,"plan":{"version":1,"goals":[]},"ledger":[]}"#,
        )?;
        // rev 8: valid JSON but non-plan object
        write_raw_revision(&paths, "00000008.json", r#"{"hello":"world","count":42}"#)?;
        // rev 9: plan missing `goals` key (must be rejected despite #[serde(default)])
        write_raw_revision(
            &paths,
            "00000009.json",
            r#"{"version":1,"revision":9,"plan":{"version":1,"brief":"no goals"},"ledger":[]}"#,
        )?;
        // rev 10: plan.version=2
        write_raw_revision(
            &paths,
            "00000010.json",
            r#"{"version":1,"revision":10,"plan":{"version":2,"goals":[]},"ledger":[]}"#,
        )?;

        let expected = read_records(&paths).last().cloned();
        let actual = read_latest_record(&paths);
        assert_eq!(actual, expected);
        assert_eq!(actual.as_ref().map(|r| r.revision), Some(5));

        let peeked = peek_plan(&paths)?;
        assert_eq!(peeked.as_ref().and_then(|p| p.revision), Some(5));
        assert_eq!(peeked, expected.map(|r| r.plan));
        Ok(())
    }

    #[test]
    fn read_latest_record_ignores_junk_and_short_stem_files()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::new()?;
        let paths = SessionPaths::new(dir.path(), "sess-junk");
        write_revision(&paths, 1, 1)?;
        write_revision(&paths, 2, 1)?;

        let valid_v99 = serde_json::to_string(&RevisionRecord {
            version: 1,
            revision: 99,
            plan: sample_plan(99, 1),
            ledger: Vec::new(),
        })?;
        // Short stem (7 digits)
        write_raw_revision(&paths, "0000099.json", &valid_v99)?;
        // Non-numeric stem
        write_raw_revision(&paths, "latest99.json", &valid_v99)?;
        write_raw_revision(&paths, "notes.json", &valid_v99)?;
        write_raw_revision(&paths, "00000099.tar.json", &valid_v99)?;
        // Wrong extension / case
        write_raw_revision(&paths, "00000099.txt", &valid_v99)?;
        write_raw_revision(&paths, "00000099.JSON", &valid_v99)?;
        write_raw_revision(&paths, ".json", &valid_v99)?;
        // Subdirectory with valid revision filename
        fs::create_dir_all(paths.revisions().join("00000100.json"))?;

        let expected = read_records(&paths).last().cloned();
        let actual = read_latest_record(&paths);
        assert_eq!(actual, expected);
        assert_eq!(actual.as_ref().map(|r| r.revision), Some(2));

        let peeked = peek_plan(&paths)?;
        assert_eq!(peeked.as_ref().and_then(|p| p.revision), Some(2));
        Ok(())
    }

    #[test]
    fn read_latest_record_accepts_empty_goals_array_but_rejects_missing_goals()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::new()?;
        let paths = SessionPaths::new(dir.path(), "sess-empty-goals");
        write_raw_revision(
            &paths,
            "00000001.json",
            r#"{"version":1,"revision":1,"plan":{"version":1,"brief":"ok","goals":[]},"ledger":[]}"#,
        )?;
        write_raw_revision(
            &paths,
            "00000002.json",
            r#"{"version":1,"revision":2,"plan":{"version":1,"brief":"missing goals"},"ledger":[]}"#,
        )?;

        let expected = read_records(&paths).last().cloned();
        let actual = read_latest_record(&paths);
        assert_eq!(actual, expected);
        assert_eq!(actual.as_ref().map(|r| r.revision), Some(1));
        Ok(())
    }

    /// Exact pre-optimization `read_records` (reads all files + double-parses `Value` -> `RevisionRecord`)
    /// used strictly by the ignored release benchmark for apples-to-apples Before vs After timing.
    fn legacy_read_records(paths: &SessionPaths) -> Vec<RevisionRecord> {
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
                let is_plan = value.get("plan").is_some_and(|p| {
                    p.get("version").and_then(Value::as_u64) == Some(1)
                        && p.get("goals").is_some_and(Value::is_array)
                });
                if value.get("version").and_then(Value::as_u64) != Some(1) || !is_plan {
                    return None;
                }
                serde_json::from_value::<RevisionRecord>(value).ok()
            })
            .collect()
    }

    #[test]
    #[ignore]
    fn bench_peek_plan_before_vs_after() -> Result<(), Box<dyn std::error::Error>> {
        println!("| R | Before (legacy read_records().last()) | After (peek_plan) | Speedup |");
        println!("|---:|---:|---:|---:|");
        for &(revs, iters) in &[(20_u64, 50_u32), (200_u64, 20_u32), (1_000_u64, 10_u32)] {
            let dir = TempDir::new()?;
            let paths = SessionPaths::new(dir.path(), &format!("bench-{revs}"));
            for rev in 1..=revs {
                write_revision(&paths, rev, 6)?;
            }
            // Also materialize goals.json to match real session hook calls
            let latest_plan = sample_plan(revs, 6);
            materialize(&paths, &latest_plan, &[])?;

            // Warmup
            let _ = legacy_read_records(&paths).last().cloned();
            let _ = peek_plan(&paths)?;

            let t0 = Instant::now();
            for _ in 0..iters {
                let records = legacy_read_records(&paths);
                let plan = select_plan(&paths, records.last())?.map(|(p, _)| p);
                std::hint::black_box(plan);
            }
            let before_ms = t0.elapsed().as_secs_f64() * 1_000.0 / f64::from(iters);

            let t1 = Instant::now();
            for _ in 0..iters {
                let plan = peek_plan(&paths)?;
                std::hint::black_box(plan);
            }
            let after_ms = t1.elapsed().as_secs_f64() * 1_000.0 / f64::from(iters);

            let speedup = before_ms / after_ms;
            println!("| {revs} | {before_ms:.3} ms | {after_ms:.3} ms | {speedup:.1}x |");
        }
        Ok(())
    }
}
