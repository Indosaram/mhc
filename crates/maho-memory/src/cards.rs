//! Transcript cards for memory events, and the bookkeeping that decides when a card is appended.
//!
//! Behaviour spec: `docs/cleanroom/specs/memory-surface.md` §11. Entry types and their data keys
//! are interface facts: old session files carry them, so one renderer serves entries this build
//! appends and entries written by earlier builds. Data that does not have the expected shape gets
//! no card, so the host falls back to its default rendering.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use maho_ext_api::{EntryRendererOptions, ExtensionApi};
use maho_ext_host::notice::{NoticeLine, NoticeSpec, NoticeTone, notice_entry_renderer};
use serde_json::{Value, json};

use crate::engine::{MemoryStore, now_iso, write_atomic};
use crate::reflection::RunRecord;
use crate::reflection_machine::ReservedRun;

pub const REFLECTION_LAUNCHED: &str = "senpi-memory.reflection-launched";
pub const REFLECTION_COMPLETION: &str = "senpi-memory.reflection-completion";
pub const REFLECTION_SUMMARY: &str = "senpi-memory.reflection-summary";
pub const HEALTH: &str = "senpi-memory.health";
pub const AGREEMENT_FLAGGED: &str = "omo-memory:agreement-flagged";
pub const SOUL_UPDATED: &str = "omo-memory:soul-updated";
pub const KIBITZER_NUDGED: &str = "omo-kibitzer:nudged";
pub const KIBITZER_GATE: &str = "omo-kibitzer:gate";
pub const KIBITZER_UNAVAILABLE: &str = "omo-kibitzer:unavailable";
pub const KIBITZER_RECALL: &str = "omo-kibitzer:recall";

/// Every entry type that gets a card.
pub const CARD_TYPES: [&str; 10] = [
    REFLECTION_LAUNCHED,
    REFLECTION_COMPLETION,
    REFLECTION_SUMMARY,
    HEALTH,
    AGREEMENT_FLAGGED,
    SOUL_UPDATED,
    KIBITZER_NUDGED,
    KIBITZER_GATE,
    KIBITZER_UNAVAILABLE,
    KIBITZER_RECALL,
];

/// The failure streak from which the health alert is considered.
pub const HEALTH_STREAK: usize = 3;

/// Register one renderer per card type, and hide the session-binding entries of earlier builds.
pub fn register_renderers(api: &mut ExtensionApi) {
    for kind in CARD_TYPES {
        api.register_entry_renderer(
            kind,
            notice_entry_renderer(move |entry| {
                card(kind, entry.data.get("data").unwrap_or(&entry.data))
            }),
            EntryRendererOptions::default(),
        );
    }
    api.register_entry_renderer(
        crate::engine::LEGACY_BINDING_ENTRY_TYPE,
        Arc::new(|_, _, _| None),
        EntryRendererOptions::default(),
    );
}

fn text<'a>(data: &'a Value, key: &str) -> Option<&'a str> {
    data.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn count(data: &Value, key: &str) -> Option<u64> {
    data.get(key).and_then(Value::as_u64)
}

fn dim(line: impl Into<String>) -> NoticeLine {
    NoticeLine {
        text: line.into(),
        tone: Some(NoticeTone::Dim),
    }
}

fn short_sha(sha: &str) -> String {
    sha.chars().take(7).collect()
}

/// `<n>ms`, `<s.s>s` or `<m>m<ss>s`.
pub fn format_duration(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{}.{}s", ms / 1_000, (ms % 1_000) / 100)
    } else {
        let seconds = ms / 1_000;
        format!("{}m{:02}s", seconds / 60, seconds % 60)
    }
}

fn plural(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn run_kind(data: &Value) -> &'static str {
    if text(data, "trigger") == Some("dream") {
        "dream"
    } else {
        "reflection"
    }
}

fn is_failure_outcome(outcome: &str) -> bool {
    !matches!(outcome, "merged" | "no_changes" | "awaiting_merge")
}

/// What to do about a repeating failure reason.
pub fn recommendation(reason: &str) -> &'static str {
    match reason {
        "timed_out" => "raise memory.reflection.timeout_minutes",
        "merge_conflict" | "parent_dirty" | "dirty_uncommitted" => {
            "commit or discard the uncommitted memory changes (see /memfs diff)"
        }
        "sandbox_unavailable" => "set memory.reflection.sandbox to auto or off",
        _ => "check that the model of memory.reflection.category is available",
    }
}

/// The card for one entry, or `None` for an unknown type or unexpected data.
pub fn card(custom_type: &str, data: &Value) -> Option<NoticeSpec> {
    match custom_type {
        REFLECTION_LAUNCHED => launched_card(data),
        REFLECTION_COMPLETION => completion_card(data),
        REFLECTION_SUMMARY => summary_card(data),
        HEALTH => health_card(data),
        AGREEMENT_FLAGGED => agreement_card(data),
        SOUL_UPDATED => soul_card(data),
        KIBITZER_NUDGED => nudged_card(data),
        KIBITZER_GATE => gate_card(data),
        KIBITZER_UNAVAILABLE => unavailable_card(data),
        KIBITZER_RECALL => recall_card(data),
        _ => None,
    }
}

fn launched_card(data: &Value) -> Option<NoticeSpec> {
    let run_id = text(data, "runId")?;
    let trigger = text(data, "trigger")?;
    let conversations = data.get("conversationIds")?.as_array()?.len() as u64;
    let mut detail = format!("category {}", text(data, "category").unwrap_or("quick"));
    if let Some(model) = text(data, "model") {
        detail.push_str(&format!(" · model {model}"));
    }
    if let Some(thinking) = text(data, "thinking") {
        detail.push_str(&format!(" · thinking {thinking}"));
    }
    Some(NoticeSpec {
        title: format!("◇ Memory {} started", run_kind(data)),
        tone: Some(NoticeTone::Accent),
        why: format!(
            "Run {run_id} ({trigger}) over {}.",
            plural(conversations, "conversation", "conversations")
        ),
        extra: vec![dim(detail)],
        expanded_line: None,
    })
}

fn completion_card(data: &Value) -> Option<NoticeSpec> {
    let run_id = text(data, "runId")?;
    let outcome = text(data, "outcome")?;
    let mut parts = vec![outcome.to_owned()];
    if let Some(files) = count(data, "filesChanged") {
        parts.push(plural(files, "file", "files"));
    }
    if let Some(sha) = text(data, "mergedCommitSha") {
        parts.push(short_sha(sha));
    }
    if let Some(ms) = count(data, "durationMs") {
        parts.push(format_duration(ms));
    }
    let failed = is_failure_outcome(outcome);
    let mut why = parts.join(" · ");
    if failed && let Some(reason) = text(data, "reason") {
        why.push_str(&format!(": {reason}"));
    }
    let mut extra = vec![dim(format!("run {run_id}"))];
    if outcome == "awaiting_merge" {
        extra.push(dim(format!(
            "branch memory-run/{run_id} is kept; run `git merge memory-run/{run_id}` in the memory repository to apply it"
        )));
    }
    if let Some(detail) = text(data, "detail") {
        extra.push(dim(detail.to_owned()));
    }
    let (title, tone) = if failed {
        (
            format!("✗ Memory {} failed", run_kind(data)),
            NoticeTone::Error,
        )
    } else {
        (
            format!("✓ Memory {} finished", run_kind(data)),
            NoticeTone::Success,
        )
    };
    Some(NoticeSpec {
        title,
        tone: Some(tone),
        why,
        extra,
        expanded_line: None,
    })
}

fn summary_card(data: &Value) -> Option<NoticeSpec> {
    let total = count(data, "count")?;
    let failed = count(data, "failedCount")?;
    let mut extra = Vec::new();
    if let (Some(oldest), Some(newest)) = (text(data, "oldestISO"), text(data, "newestISO")) {
        extra.push(dim(format!("from {oldest} to {newest}")));
    }
    if let Some(fingerprint) = text(data, "dominantFingerprint") {
        extra.push(dim(format!("most common result: {fingerprint}")));
    }
    Some(NoticeSpec {
        title: "◇ Memory runs finished while you were away".to_owned(),
        tone: Some(if failed > 0 {
            NoticeTone::Warning
        } else {
            NoticeTone::Accent
        }),
        why: format!(
            "{} finished, {failed} failed.",
            plural(total, "run", "runs")
        ),
        extra,
        expanded_line: None,
    })
}

fn health_card(data: &Value) -> Option<NoticeSpec> {
    let streak = count(data, "streak")?;
    let reason = text(data, "lastReason")?;
    let mut extra = vec![dim(format!(
        "what to do: {}",
        text(data, "recommendation").unwrap_or_else(|| recommendation(reason))
    ))];
    if let Some(detail) = text(data, "lastDetail") {
        extra.push(dim(detail.to_owned()));
    }
    if let Some(since) = text(data, "sinceISO") {
        extra.push(dim(format!("failing since {since}")));
    }
    Some(NoticeSpec {
        title: "⚠ Memory reflection keeps failing".to_owned(),
        tone: Some(NoticeTone::Warning),
        why: format!("{streak} runs in a row ended with {reason}."),
        extra,
        expanded_line: None,
    })
}

fn agreement_card(data: &Value) -> Option<NoticeSpec> {
    let id = text(data, "id")?;
    let agreement = text(data, "text")?;
    let times = count(data, "n")?;
    Some(NoticeSpec {
        title: "⚠ An agreement keeps being broken".to_owned(),
        tone: Some(NoticeTone::Warning),
        why: format!(
            "\"{agreement}\" was broken {}.",
            plural(times, "time", "times")
        ),
        extra: vec![dim(format!(
            "/agreements ack {id} to reset it, /agreements drop {id} to remove it"
        ))],
        expanded_line: None,
    })
}

fn soul_card(data: &Value) -> Option<NoticeSpec> {
    let sha = text(data, "sha")?;
    let subject = text(data, "subject").unwrap_or("memory update");
    let paths: Vec<&str> = data
        .get("affectedPaths")
        .and_then(Value::as_array)
        .map(|paths| paths.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    Some(NoticeSpec {
        title: "◇ Persona changed".to_owned(),
        tone: Some(NoticeTone::Accent),
        why: format!("{subject} ({})", short_sha(sha)),
        extra: if paths.is_empty() {
            Vec::new()
        } else {
            vec![dim(paths.join(", "))]
        },
        expanded_line: None,
    })
}

fn version_one(data: &Value) -> bool {
    count(data, "version") == Some(1)
}

fn nudged_card(data: &Value) -> Option<NoticeSpec> {
    if !version_one(data) {
        return None;
    }
    let nudges: Vec<(&str, &str)> = data
        .get("nudges")?
        .as_array()?
        .iter()
        .filter_map(|nudge| Some((text(nudge, "path")?, text(nudge, "hint")?)))
        .collect();
    let ((first_path, first_hint), rest) = nudges.split_first()?;
    Some(NoticeSpec {
        title: "Aha moment!".to_owned(),
        tone: Some(NoticeTone::Accent),
        why: format!("{first_hint} ({first_path})"),
        extra: rest
            .iter()
            .map(|(path, hint)| dim(format!("{path}: {hint}")))
            .collect(),
        expanded_line: None,
    })
}

fn gate_card(data: &Value) -> Option<NoticeSpec> {
    if !version_one(data) {
        return None;
    }
    let status = text(data, "status")?;
    let why = text(data, "cause")
        .or_else(|| text(data, "reason"))
        .unwrap_or("no reason recorded")
        .to_owned();
    let mut detail = Vec::new();
    if let Some(model) = text(data, "model") {
        detail.push(format!("model {model}"));
    }
    if let Some(failures) = count(data, "consecutiveFailures") {
        detail.push(plural(failures, "failure in a row", "failures in a row"));
    }
    Some(NoticeSpec {
        title: format!("Memory advisor {status}"),
        tone: Some(NoticeTone::Warning),
        why,
        extra: if detail.is_empty() {
            Vec::new()
        } else {
            vec![dim(detail.join(" · "))]
        },
        expanded_line: None,
    })
}

fn unavailable_card(data: &Value) -> Option<NoticeSpec> {
    if !version_one(data) {
        return None;
    }
    let category = text(data, "category")?;
    let mut extra = Vec::new();
    if let Some(cause) = text(data, "cause") {
        extra.push(dim(cause.to_owned()));
    }
    Some(NoticeSpec {
        title: "Memory advisor off".to_owned(),
        tone: Some(NoticeTone::Dim),
        why: format!("No model is available for category {category}."),
        extra,
        expanded_line: None,
    })
}

fn recall_card(data: &Value) -> Option<NoticeSpec> {
    let paths: Vec<&str> = data
        .get("paths")?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    if paths.is_empty() {
        return None;
    }
    Some(NoticeSpec {
        title: "Stored memory recalled".to_owned(),
        tone: Some(NoticeTone::Dim),
        why: paths.join(", "),
        extra: Vec::new(),
        expanded_line: None,
    })
}

/// The data of a `senpi-memory.reflection-launched` entry.
pub fn launched_data(
    run: &ReservedRun,
    identity: &str,
    category: &str,
    model: Option<&str>,
    backlog_steps: usize,
) -> Value {
    let mut data = json!({
        "runId": run.run_id,
        "identity": identity,
        "trigger": run.request.trigger,
        "category": category,
        "conversationIds": run.request.conversation_ids,
        "backlogSteps": backlog_steps,
        "startedAt": now_iso(),
    });
    if let Some(model) = model {
        data["model"] = json!(model);
    }
    data
}

/// The data of a `senpi-memory.reflection-completion` entry: the run record's own keys.
pub fn completion_data(record: &RunRecord) -> Value {
    serde_json::to_value(record).unwrap_or(Value::Null)
}

#[cfg(test)]
std::thread_local! {
    static RUN_RECORDS_FILE_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

const AWAY_SUMMARY_SKEW_BUFFER_MS: i64 = 60_000;

/// Every run record of the identity, oldest first.
pub fn run_records(store: &MemoryStore) -> Vec<RunRecord> {
    run_records_since(store, None)
}

/// Run records whose file modification time is at or after `cutoff` (plus any file whose `mtime`
/// cannot be read), oldest first.
fn run_records_since(store: &MemoryStore, cutoff: Option<SystemTime>) -> Vec<RunRecord> {
    let mut records: Vec<RunRecord> = std::fs::read_dir(store.paths.reflection.join("completions"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| match cutoff {
            Some(cutoff) => entry
                .metadata()
                .ok()
                .and_then(|meta| meta.modified().ok())
                .is_none_or(|modified| modified >= cutoff),
            None => true,
        })
        .filter_map(|entry| {
            #[cfg(test)]
            RUN_RECORDS_FILE_READS.with(|reads| reads.set(reads.get() + 1));
            RunRecord::parse(&std::fs::read_to_string(entry.path()).ok()?).ok()
        })
        .collect();
    records.sort_by(|left, right| left.finished_at.cmp(&right.finished_at));
    records
}

fn away_cutoff(last_start: &str) -> Option<SystemTime> {
    let millis = crate::time_format::parse_millis(last_start)?;
    let buffered = millis.saturating_sub(AWAY_SUMMARY_SKEW_BUFFER_MS);
    if buffered <= 0 {
        return Some(UNIX_EPOCH);
    }
    u64::try_from(buffered)
        .ok()
        .map(|ms| UNIX_EPOCH + Duration::from_millis(ms))
}

fn completion_record(store: &MemoryStore, run_id: &str) -> Option<RunRecord> {
    let path = store
        .paths
        .reflection
        .join("completions")
        .join(format!("{run_id}.json"));
    RunRecord::parse(&std::fs::read_to_string(path).ok()?).ok()
}

/// The data of a `senpi-memory.health` entry when the newest runs keep failing the same way.
pub fn health_data(store: &MemoryStore) -> Option<Value> {
    let records = run_records(store);
    let newest = records.last()?;
    if newest.consecutive_failures < HEALTH_STREAK || !newest.outcome.is_failure() {
        return None;
    }
    let previous = records.get(records.len().checked_sub(2)?)?;
    if !previous.outcome.is_failure() || previous.outcome != newest.outcome {
        return None;
    }
    let reason = newest.outcome.to_string();
    let streak_start = records.len().saturating_sub(newest.consecutive_failures);
    let since = records
        .get(streak_start)
        .map_or(newest.started_at.as_str(), |record| {
            record.started_at.as_str()
        });
    Some(json!({
        "schemaVersion": 1,
        "identity": store.identity,
        "streak": newest.consecutive_failures,
        "fingerprint": reason,
        "lastReason": reason,
        "sinceISO": since,
        "recommendation": recommendation(&reason),
    }))
}

/// Runs this session launched or reserved, which of them already got a completion card, and which
/// health fingerprints were already raised.
#[derive(Debug, Default)]
pub struct CompletionTracker {
    launched: BTreeSet<String>,
    noticed: BTreeSet<String>,
    alerted: BTreeSet<String>,
    watching: bool,
}

impl CompletionTracker {
    pub fn launched(&mut self, run_id: &str) {
        self.launched.insert(run_id.to_owned());
    }

    /// Whether the caller must start the completion watch: a launched run is unfinished and no
    /// watch runs yet.
    pub fn start_watch(&mut self) -> bool {
        !self.watching && self.keep_watching()
    }

    /// Whether a launched run is still unfinished; when none is, the watch is over.
    pub fn keep_watching(&mut self) -> bool {
        self.watching = !self.launched.is_subset(&self.noticed);
        self.watching
    }

    /// The watch ended before every launched run finished.
    pub fn stop_watch(&mut self) {
        self.watching = false;
    }

    /// Records of launched runs that finished since the last call; each run is returned once.
    pub fn take_finished(&mut self, store: &MemoryStore) -> Vec<RunRecord> {
        let waiting: Vec<String> = self.launched.difference(&self.noticed).cloned().collect();
        let mut finished = Vec::new();
        for run_id in waiting {
            if let Some(record) = completion_record(store, &run_id) {
                self.noticed.insert(run_id);
                finished.push(record);
            }
        }
        finished
    }

    /// The health alert data, at most once per fingerprint for this tracker.
    pub fn health(&mut self, store: &MemoryStore) -> Option<Value> {
        let data = health_data(store)?;
        let fingerprint = data.get("fingerprint")?.as_str()?.to_owned();
        self.alerted.insert(fingerprint).then_some(data)
    }
}

fn seen_path(store: &MemoryStore) -> std::path::PathBuf {
    store.paths.notices.join("reflection-seen.json")
}

const SEEN_KEEP: usize = 200;

fn read_seen(store: &MemoryStore) -> (Option<String>, Vec<String>) {
    let Some(value) = std::fs::read_to_string(seen_path(store))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
    else {
        return (None, Vec::new());
    };
    let last_start = text(&value, "lastStart").map(str::to_owned);
    let shown = value
        .get("shown")
        .and_then(Value::as_array)
        .map(|ids| {
            ids.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    (last_start, shown)
}

fn write_seen(store: &MemoryStore, last_start: Option<&str>, shown: &[String]) {
    let keep = &shown[shown.len().saturating_sub(SEEN_KEEP)..];
    let _ignored = std::fs::create_dir_all(&store.paths.notices);
    let written = write_atomic(
        &seen_path(store),
        json!({"lastStart": last_start, "shown": keep})
            .to_string()
            .as_bytes(),
    );
    if let Err(error) = written {
        crate::engine::warn(&format!("memory notices: {error}"));
    }
}

/// Remember that a completion card was shown for `run_id`, so the next session's summary skips it.
pub fn mark_shown(store: &MemoryStore, run_id: &str) {
    let (last_start, mut shown) = read_seen(store);
    if !shown.iter().any(|id| id == run_id) {
        shown.push(run_id.to_owned());
    }
    write_seen(store, last_start.as_deref(), &shown);
}

/// At session start: the summary data when at least two runs finished since the previous start and
/// none of them was shown, then record this start.
pub fn away_summary(store: &MemoryStore, now: &str) -> Option<Value> {
    let (last_start, shown) = read_seen(store);
    let unseen: Vec<RunRecord> = match &last_start {
        Some(last) => run_records_since(store, away_cutoff(last))
            .into_iter()
            .filter(|record| record.finished_at.as_str() > last.as_str())
            .filter(|record| !shown.contains(&record.run_id))
            .collect(),
        None => Vec::new(),
    };
    write_seen(store, Some(now), &shown);
    format_away_summary(&unseen)
}

fn format_away_summary(unseen: &[RunRecord]) -> Option<Value> {
    if unseen.len() < 2 {
        return None;
    }
    let failed = unseen
        .iter()
        .filter(|record| record.outcome.is_failure())
        .count();
    let mut tally: BTreeMap<String, usize> = BTreeMap::new();
    for record in unseen {
        *tally.entry(record.outcome.to_string()).or_default() += 1;
    }
    let dominant = tally
        .into_iter()
        .max_by(|left, right| left.1.cmp(&right.1).then(right.0.cmp(&left.0)))
        .map(|(outcome, _)| outcome);
    Some(json!({
        "count": unseen.len(),
        "failedCount": failed,
        "oldestISO": unseen.first().map(|record| record.finished_at.clone()),
        "newestISO": unseen.last().map(|record| record.finished_at.clone()),
        "dominantFingerprint": dominant,
    }))
}

#[cfg(test)]
fn away_summary_full_scan(store: &MemoryStore, now: &str) -> Option<Value> {
    let (last_start, shown) = read_seen(store);
    let unseen: Vec<RunRecord> = match &last_start {
        Some(last) => run_records(store)
            .into_iter()
            .filter(|record| record.finished_at.as_str() > last.as_str())
            .filter(|record| !shown.contains(&record.run_id))
            .collect(),
        None => Vec::new(),
    };
    write_seen(store, Some(now), &shown);
    format_away_summary(&unseen)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reflection_machine::{ReflectionOutcome, ReflectionTrigger};

    fn store(dir: &std::path::Path) -> MemoryStore {
        let store = MemoryStore::new(dir, "proj-12345678");
        store.open().expect("open");
        store
    }

    fn record(run_id: &str, outcome: ReflectionOutcome, streak: usize, at: &str) -> RunRecord {
        RunRecord {
            schema_version: 1,
            run_id: run_id.to_owned(),
            identity: "proj-12345678".to_owned(),
            category: "quick".to_owned(),
            model: "test/model".to_owned(),
            conversation_ids: vec!["c1".to_owned()],
            trigger: ReflectionTrigger::StepCount,
            origin: None,
            outcome,
            started_at: at.to_owned(),
            finished_at: at.to_owned(),
            duration_ms: 1_500,
            files_changed: 0,
            consecutive_failures: streak,
            sandboxed: false,
            detail: None,
        }
    }

    fn write_record(store: &MemoryStore, record: &RunRecord) {
        let dir = store.paths.reflection.join("completions");
        std::fs::create_dir_all(&dir).expect("completions");
        std::fs::write(
            dir.join(format!("{}.json", record.run_id)),
            record.render().expect("render"),
        )
        .expect("write");
    }

    #[test]
    fn an_old_completion_entry_shows_files_and_short_sha_when_collapsed() {
        let data = json!({
            "runId": "reflection-run-9",
            "identity": "proj-12345678",
            "category": "quick",
            "conversationIds": ["c1"],
            "trigger": "step-count",
            "outcome": "merged",
            "startedAt": "2026-12-01T10:00:00.000Z",
            "finishedAt": "2026-12-01T10:01:05.000Z",
            "durationMs": 65_000,
            "mergedCommitSha": "4e1c9a07b",
            "filesChanged": 3,
        });
        let spec = card(REFLECTION_COMPLETION, &data).expect("a card");
        let collapsed = format!("{}\n{}", spec.title, spec.why);
        assert!(collapsed.contains("3 files"), "{collapsed}");
        assert!(collapsed.contains("4e1c9a0"), "{collapsed}");
        assert!(collapsed.contains("1m05s"), "{collapsed}");
    }

    #[test]
    fn a_failed_completion_names_the_reason() {
        let data = json!({"runId": "r", "outcome": "failed", "reason": "model unavailable"});
        let spec = card(REFLECTION_COMPLETION, &data).expect("a card");
        assert_eq!(spec.tone, Some(NoticeTone::Error));
        assert!(spec.why.contains("model unavailable"), "{}", spec.why);
    }

    #[test]
    fn durations_use_three_forms() {
        assert_eq!(format_duration(250), "250ms");
        assert_eq!(format_duration(4_350), "4.3s");
        assert_eq!(format_duration(125_000), "2m05s");
    }

    #[test]
    fn a_nudge_entry_of_another_version_falls_back_to_default_rendering() {
        let nudges = json!([{"path": "notes/build.md", "hint": "use the local verify script"}]);
        assert!(card(KIBITZER_NUDGED, &json!({"version": 7, "nudges": nudges})).is_none());
        let spec = card(KIBITZER_NUDGED, &json!({"version": 1, "nudges": nudges})).expect("a card");
        assert_eq!(spec.title, "Aha moment!");
        assert_eq!(spec.why, "use the local verify script (notes/build.md)");
        assert!(spec.extra.is_empty());
    }

    #[test]
    fn further_nudges_are_dimmed_details_with_their_paths() {
        let nudges = json!([
            {"path": "notes/build.md", "hint": "use the local verify script"},
            {"path": "notes/deploy.md", "hint": "deploys go through the staging host"},
        ]);
        let spec = card(KIBITZER_NUDGED, &json!({"version": 1, "nudges": nudges})).expect("a card");
        assert_eq!(spec.extra.len(), 1);
        assert_eq!(
            spec.extra[0].text,
            "notes/deploy.md: deploys go through the staging host"
        );
        assert_eq!(spec.extra[0].tone, Some(NoticeTone::Dim));
    }

    #[test]
    fn empty_data_gets_no_card_for_any_listed_type() {
        assert_eq!(CARD_TYPES.len(), 10);
        for kind in CARD_TYPES {
            assert!(
                card(kind, &json!({})).is_none(),
                "{kind}: empty data gets no card"
            );
        }
    }

    #[test]
    fn unexpected_data_gets_no_card() {
        assert!(card(REFLECTION_LAUNCHED, &json!({"runId": 3})).is_none());
        assert!(card(HEALTH, &json!({})).is_none());
        assert!(card("something-else", &json!({"runId": "r"})).is_none());
    }

    #[test]
    fn an_agreement_card_names_both_commands() {
        let data =
            json!({"id": "a1b2c3d4e5f6", "text": "ask before pushing", "n": 3, "by": "agent"});
        let spec = card(AGREEMENT_FLAGGED, &data).expect("a card");
        let lines: Vec<&str> = spec.extra.iter().map(|line| line.text.as_str()).collect();
        assert!(lines[0].contains("/agreements ack a1b2c3d4e5f6"));
        assert!(lines[0].contains("/agreements drop a1b2c3d4e5f6"));
    }

    #[test]
    fn a_launched_run_is_reported_once_after_its_completion_appears() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let mut tracker = CompletionTracker::default();
        tracker.launched("reflection-run-4");
        assert!(tracker.take_finished(&store).is_empty());
        write_record(
            &store,
            &record(
                "reflection-run-4",
                ReflectionOutcome::Merged,
                0,
                "2026-12-01T10:00:00.000Z",
            ),
        );
        assert!(tracker.start_watch());
        assert!(!tracker.start_watch(), "one watch at a time");
        assert!(tracker.keep_watching());
        let first = tracker.take_finished(&store);
        assert!(!tracker.keep_watching());
        assert!(!tracker.start_watch(), "nothing left to watch");
        tracker.launched("reflection-run-5");
        assert!(tracker.start_watch(), "a later run is watched again");
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].run_id, "reflection-run-4");
        assert!(
            tracker.take_finished(&store).is_empty(),
            "a second settle appends nothing"
        );
    }

    #[test]
    fn three_failures_with_one_reason_raise_one_health_alert_per_session() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        for (index, at) in [
            "2026-12-01T10:00:00.000Z",
            "2026-12-01T11:00:00.000Z",
            "2026-12-01T12:00:00.000Z",
        ]
        .iter()
        .enumerate()
        {
            write_record(
                &store,
                &record(
                    &format!("reflection-run-{index}"),
                    ReflectionOutcome::TimedOut,
                    index + 1,
                    at,
                ),
            );
        }
        let mut tracker = CompletionTracker::default();
        let alert = tracker.health(&store).expect("an alert");
        assert_eq!(alert["streak"], 3);
        assert_eq!(alert["lastReason"], "timed_out");
        assert_eq!(
            alert["recommendation"],
            "raise memory.reflection.timeout_minutes"
        );
        assert!(tracker.health(&store).is_none());
        assert!(card(HEALTH, &alert).is_some());
    }

    #[test]
    fn mixed_failure_reasons_raise_no_health_alert() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        write_record(
            &store,
            &record(
                "r1",
                ReflectionOutcome::Failed,
                2,
                "2026-12-01T10:00:00.000Z",
            ),
        );
        write_record(
            &store,
            &record(
                "r2",
                ReflectionOutcome::TimedOut,
                3,
                "2026-12-01T11:00:00.000Z",
            ),
        );
        assert!(health_data(&store).is_none());
    }

    #[test]
    fn runs_finished_while_away_are_summarised_at_the_next_start() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        assert!(away_summary(&store, "2026-12-01T09:00:00.000Z").is_none());
        write_record(
            &store,
            &record(
                "r1",
                ReflectionOutcome::Merged,
                0,
                "2026-12-01T10:00:00.000Z",
            ),
        );
        write_record(
            &store,
            &record(
                "r2",
                ReflectionOutcome::Failed,
                1,
                "2026-12-01T11:00:00.000Z",
            ),
        );
        write_record(
            &store,
            &record(
                "r3",
                ReflectionOutcome::Merged,
                0,
                "2026-12-01T12:00:00.000Z",
            ),
        );
        mark_shown(&store, "r3");
        let summary = away_summary(&store, "2026-12-01T13:00:00.000Z").expect("a summary");
        assert_eq!(summary["count"], 2);
        assert_eq!(summary["failedCount"], 1);
        assert_eq!(summary["oldestISO"], "2026-12-01T10:00:00.000Z");
        assert!(card(REFLECTION_SUMMARY, &summary).is_some());
        assert!(
            away_summary(&store, "2026-12-01T14:00:00.000Z").is_none(),
            "the same runs are not summarised twice"
        );
    }

    fn set_mtime(path: &std::path::Path, secs: u64) {
        let when = UNIX_EPOCH + Duration::from_secs(secs);
        std::fs::File::options()
            .write(true)
            .open(path)
            .expect("open")
            .set_modified(when)
            .expect("set_modified");
    }

    #[test]
    fn away_summary_skips_old_completions_and_handles_skew_sync_and_bad_timestamp() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        // Establish lastStart = 2026-12-01T10:00:00.000Z (epoch 1796119200).
        assert!(away_summary(&store, "2026-12-01T10:00:00.000Z").is_none());

        let completions = store.paths.reflection.join("completions");
        for i in 0..40 {
            let rec = record(
                &format!("old-{i:04}"),
                ReflectionOutcome::Merged,
                0,
                "2025-01-01T00:00:00.000Z",
            );
            write_record(&store, &rec);
            set_mtime(
                &completions.join(format!("{}.json", rec.run_id)),
                1_735_689_600 + i,
            );
        }

        // Skew case: mtime is 30s before lastStart (inside 60s buffer), finished_at > lastStart.
        let skew_rec = record(
            "skew-new",
            ReflectionOutcome::Merged,
            0,
            "2026-12-01T10:00:05.000Z",
        );
        write_record(&store, &skew_rec);
        set_mtime(&completions.join("skew-new.json"), 1_796_119_170);

        // Normal new completion.
        let fresh_rec = record(
            "fresh-new",
            ReflectionOutcome::Failed,
            1,
            "2026-12-01T10:05:00.000Z",
        );
        write_record(&store, &fresh_rec);
        set_mtime(&completions.join("fresh-new.json"), 1_796_119_500);

        // Sync-copied old completion: mtime is newer than lastStart, finished_at is old -> filtered out.
        let sync_old = record(
            "sync-old",
            ReflectionOutcome::Merged,
            0,
            "2025-06-01T00:00:00.000Z",
        );
        write_record(&store, &sync_old);
        set_mtime(&completions.join("sync-old.json"), 1_796_119_600);

        RUN_RECORDS_FILE_READS.with(|c| c.set(0));
        let summary = away_summary(&store, "2026-12-01T11:00:00.000Z").expect("summary");
        let reads = RUN_RECORDS_FILE_READS.with(|c| c.get());
        assert_eq!(summary["count"], 2);
        assert_eq!(summary["failedCount"], 1);
        assert_eq!(
            reads, 3,
            "only completions within/after cutoff should be read, not the 40 old files"
        );

        // Unparseable lastStart falls back to reading all completions instead of skipping.
        write_seen(&store, Some("not-a-timestamp"), &[]);
        RUN_RECORDS_FILE_READS.with(|c| c.set(0));
        let _ = away_summary(&store, "2026-12-01T12:00:00.000Z");
        assert_eq!(RUN_RECORDS_FILE_READS.with(|c| c.get()), 43);
    }

    #[test]
    fn benchmark_away_summary_before_and_after() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let completions = store.paths.reflection.join("completions");
        for i in 0..300 {
            let rec = record(
                &format!("hist-{i:04}"),
                ReflectionOutcome::Merged,
                0,
                "2025-01-01T00:00:00.000Z",
            );
            write_record(&store, &rec);
            set_mtime(
                &completions.join(format!("{}.json", rec.run_id)),
                1_735_689_600 + i,
            );
        }

        write_seen(&store, Some("2026-12-01T10:00:00.000Z"), &[]);
        let t0 = std::time::Instant::now();
        let before = away_summary_full_scan(&store, "2026-12-01T11:00:00.000Z");
        let before_elapsed = t0.elapsed();

        write_seen(&store, Some("2026-12-01T10:00:00.000Z"), &[]);
        RUN_RECORDS_FILE_READS.with(|c| c.set(0));
        let t1 = std::time::Instant::now();
        let after = away_summary(&store, "2026-12-01T11:00:00.000Z");
        let after_elapsed = t1.elapsed();
        let reads = RUN_RECORDS_FILE_READS.with(|c| c.get());

        assert_eq!(before, after);
        assert_eq!(reads, 0);
        assert!(
            after_elapsed < before_elapsed,
            "mtime-filtered away_summary ({after_elapsed:?}) should beat full scan ({before_elapsed:?})"
        );
    }
}
