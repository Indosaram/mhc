//! The facts lane: durable facts pulled from a finished conversation into `notes/facts/`.
//!
//! Behaviour spec: `docs/cleanroom/specs/memory-engine.md` §7. Records are validated by
//! [`crate::facts_extraction`], appended by [`crate::facts_note`] and [`crate::people_store`],
//! committed with [`crate::facts_commit::commit_message`], and retried under
//! [`crate::failure_backoff`].
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;

use std::time::Duration;

use serde_json::Value;

use crate::engine::{
    EngineConfig, MemoryStore, conversation_turns, newest_within, now_iso, render_turns,
    restore_snapshot, snapshot_files, write_atomic,
};
use crate::facts_extraction::{FactsExtractionRecord, parse_facts_extraction_jsonl};
use crate::facts_failures_schema::{
    FactsFailureReason, FactsFailureRecord, FactsFailureState, parse_failures_file,
    render_failures_file,
};
use crate::facts_queue::{Consumed, ConsumedMark};
use crate::failure_backoff::{
    ApplyFailureInput, FailureFilter, FailureReason, FailureRecord, FailureState, FailureTarget,
    apply_failure, clear_for_retry,
};
use crate::receipts::{Receipt, ReceiptEvent, ReceiptKind};
use crate::records::{Observation, Person};

/// Default `memory.facts.debounce_settles`.
pub const DEFAULT_DEBOUNCE: u64 = 4;
/// Longest transcript one extraction reads.
pub const MAX_TRANSCRIPT_CHARS: usize = 48_000;
/// Bound on one extraction model call.
pub const MODEL_TIMEOUT: Duration = Duration::from_secs(120);
/// How long a detached extraction waits for one still running in another process.
pub const DETACHED_LOCK_WAIT: Duration = Duration::from_secs(180);
const MAX_RECORDS: usize = 8;
const FAILURE_RANGE: &str = "unextracted";

pub type ModelFuture = Pin<Box<dyn Future<Output = Result<String, String>> + Send>>;

/// A text-in, text-out model call with no tools; the engine's only view of a provider.
pub trait TextModel: Send + Sync {
    fn complete(&self, system: String, user: String) -> ModelFuture;
}

const EXTRACTION_PROMPT: &str = "You read a conversation between a person and a coding agent and \
pick out facts worth keeping for later sessions.\n\
Reply with JSON Lines only: one JSON object per line, nothing before or after, no code fences.\n\
Each object has exactly these keys:\n\
- {\"scope\":\"project\",\"text\":...,\"date\":\"YYYY-MM-DD\"} for a fact about the project or \
the work;\n\
- {\"scope\":\"person\",\"person\":{\"name\":...,\"aliases\":[...]},\"text\":...,\"date\":\
\"YYYY-MM-DD\"} for a fact about a specific person (aliases may be an empty list).\n\
Keep only facts and decisions that were stated outright and will still hold next week. Leave out \
guesses, plans in progress, temporary state, and anything a reader would learn from the code \
itself. Write each text as one plain sentence. Emit at most 8 lines. When nothing qualifies, \
reply with nothing at all.";

const AGREEMENT_PROMPT: &str = "\n\nStanding agreements. The person and the agent keep working \
agreements (rules the person set for how the agent works). The known ones are listed before the \
conversation with their ids. When a user message in the conversation shows the agent broke one \
of them, or the person states a new standing rule for the agent, add a line of this shape (these lines do not count toward the 8-line limit for facts):\n\
{\"record\":\"record_agreement\",\"action\":\"reaffirm\",\"id\":<listed id>,\"date\":\"YYYY-MM-DD\",\
\"source\":{\"sessionId\":<conversation id>,\"messageId\":<id of that user message>}} for a known \
agreement that was broken again, or\n\
{\"record\":\"record_agreement\",\"action\":\"new\",\"applies\":\"global\" or \"project\",\"text\":\
<the rule in one line of at most 240 characters>,\"date\":\"YYYY-MM-DD\",\"source\":{...}} for a rule \
not listed yet. The message id is the one shown in brackets after `user` in the conversation. \
Only record what a user message says outright.";

/// The known agreements as the facts model sees them: id, scope and text, active ones first.
fn known_agreements(agreements: &crate::agreements::Agreements) -> String {
    let mut ordered: Vec<&crate::agreements::Agreement> = agreements
        .entries
        .iter()
        .filter(|entry| !entry.blocks_work())
        .collect();
    ordered.extend(agreements.blocking());
    if ordered.is_empty() {
        return "Known agreements: none yet.".to_owned();
    }
    let lines: Vec<String> = ordered
        .iter()
        .map(|entry| format!("- {} [{}] {}", entry.id, entry.scope, entry.text))
        .collect();
    format!("Known agreements:\n{}", lines.join("\n"))
}

fn read_agreements(store: &MemoryStore) -> crate::agreements::Agreements {
    std::fs::read_to_string(store.paths.repo.join(AGREEMENTS_PATH))
        .map(|text| crate::agreements::Agreements::parse(&text))
        .unwrap_or_default()
}

/// Where agreements live in the repository.
pub const AGREEMENTS_PATH: &str = "system/agreements.md";

/// The description a new `system/agreements.md` is written with.
pub const AGREEMENTS_DESCRIPTION: &str =
    "Agreements - standing working agreements between the person and the agent";

/// `memory.agreements.*` for an identity, or `None` when agreements are off.
pub fn agreement_limits(config: &EngineConfig) -> Option<crate::agreements::AgentLimits> {
    config
        .flag("/agreements/enabled", true)
        .then(|| crate::agreements::AgentLimits {
            needs_human_threshold: u32::try_from(
                config.number("/agreements/needs_human_threshold", 3).max(1),
            )
            .unwrap_or(u32::MAX),
            max_items: usize::try_from(config.number("/agreements/max_items", 64).clamp(8, 256))
                .unwrap_or(64),
        })
}

/// A [`TextModel`] answered by a child `mhc -p --no-tools`: the instructions go in through
/// `--append-system-prompt`, the transcript through a prompt file, and stdout is the reply.
pub struct ProcessModel {
    pub child: std::sync::Arc<dyn crate::reflection_lane::ReflectionChild>,
    /// The models to try in order; one its provider refuses for now gives way to the next. Empty
    /// leaves the child its own default.
    pub models: Vec<String>,
    pub work_dir: std::path::PathBuf,
    pub cwd: std::path::PathBuf,
    /// The memory root, which stays read-only for the child outside `work_dir`.
    pub memory_root: std::path::PathBuf,
    /// `memory.reflection.sandbox`, which also covers this child (`memory-surface.md` §12.1).
    pub sandbox: crate::sandbox::SandboxMode,
}

impl ProcessModel {
    fn launch(
        &self,
        system: &str,
        user: &str,
    ) -> Result<crate::reflection_lane::ChildLaunch, String> {
        std::fs::create_dir_all(&self.work_dir).map_err(|error| error.to_string())?;
        let instructions = self.work_dir.join("instructions.md");
        let prompt = self.work_dir.join("prompt.md");
        std::fs::write(&instructions, system)
            .and_then(|()| std::fs::write(&prompt, user))
            .map_err(|error| error.to_string())?;
        let mut args = vec![
            "-p".to_owned(),
            "--mode".to_owned(),
            "text".to_owned(),
            "--no-tools".to_owned(),
            "--no-session".to_owned(),
            "--no-context-files".to_owned(),
            "--no-skills".to_owned(),
        ];
        args.push("--append-system-prompt".to_owned());
        args.push(instructions.to_string_lossy().into_owned());
        args.push("--".to_owned());
        args.push(format!("@{}", prompt.display()));
        args.push("Extract the facts from the conversation in the attached file.".to_owned());
        let mut env = vec![(crate::engine::LANE_ENV.to_owned(), "facts".to_owned())];
        let host = crate::sandbox::SystemSandboxHost;
        let mut protected = vec![self.memory_root.clone()];
        protected.extend(crate::sandbox::protected_agent_paths(&host));
        let grants = crate::sandbox::Grants {
            run: vec![self.work_dir.clone()],
            protected,
        };
        let wrapper = match crate::sandbox::plan(self.sandbox, &host, &grants, &self.work_dir) {
            crate::sandbox::SandboxPlan::Plain => Vec::new(),
            crate::sandbox::SandboxPlan::Wrapped { prefix, temp } => {
                env.push(("TMPDIR".to_owned(), temp.to_string_lossy().into_owned()));
                prefix
            }
            crate::sandbox::SandboxPlan::Unsandboxed { warning } => {
                crate::engine::warn(&format!("memory facts child {warning}"));
                Vec::new()
            }
            crate::sandbox::SandboxPlan::Refused { reason } => return Err(reason),
        };
        Ok(crate::reflection_lane::ChildLaunch {
            worktree: self.cwd.clone(),
            args,
            env,
            timeout: MODEL_TIMEOUT,
            log: self.work_dir.join("child.log"),
            output: self.work_dir.join("reply.jsonl"),
            wrapper,
            extra_rules: None,
            without_repository_credentials: false,
        })
    }
}

impl TextModel for ProcessModel {
    fn complete(&self, system: String, user: String) -> ModelFuture {
        let prepared = self.launch(&system, &user);
        let child = std::sync::Arc::clone(&self.child);
        let mut models = self.models.clone().into_iter();
        Box::pin(async move {
            let prepared = prepared?;
            let mut model = models.next();
            loop {
                let mut launch = prepared.clone();
                if let Some(model) = &model {
                    launch
                        .args
                        .splice(0..0, ["--model".to_owned(), model.clone()]);
                }
                let child = std::sync::Arc::clone(&child);
                let exit = tokio::task::spawn_blocking(move || child.run(&launch))
                    .await
                    .map_err(|error| error.to_string())?;
                let cause = match exit {
                    crate::reflection_lane::ChildExit::Exited { success: true } => {
                        return std::fs::read_to_string(&prepared.output)
                            .map_err(|error| error.to_string());
                    }
                    crate::reflection_lane::ChildExit::Exited { success: false } => {
                        crate::reflection_lane::child_error(&prepared.log)
                    }
                    crate::reflection_lane::ChildExit::TimedOut => {
                        return Err("the extraction child timed out".to_owned());
                    }
                    crate::reflection_lane::ChildExit::StartFailed(error) => return Err(error),
                };
                let Some(cause) = cause else {
                    return Err("the extraction child exited with an error".to_owned());
                };
                if provider_refused(&cause)
                    && let Some(next) = models.next()
                {
                    crate::engine::warn(&format!(
                        "memory facts: {} is unavailable, trying {next}: {cause}",
                        model.as_deref().unwrap_or("the default model"),
                    ));
                    model = Some(next);
                    continue;
                }
                return Err(format!(
                    "the extraction child exited with an error: {cause}"
                ));
            }
        })
    }
}

static RUNNING: Mutex<Option<HashSet<String>>> = Mutex::new(None);

/// Marks an extraction as running for an identity in this process; released on drop.
pub struct RunningGuard(String);

impl RunningGuard {
    pub fn try_start(identity: &str) -> Option<Self> {
        let mut running = RUNNING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        running
            .get_or_insert_with(HashSet::new)
            .insert(identity.to_owned())
            .then(|| Self(identity.to_owned()))
    }
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        let mut running = RUNNING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(set) = running.as_mut() {
            set.remove(&self.0);
        }
    }
}

/// How one extraction ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FactsOutcome {
    /// Nothing new since the watermark, or the session is backing off.
    Skipped(String),
    /// The model found nothing; the watermark still advanced.
    NoFacts,
    Committed {
        sha: String,
        applied: usize,
        dropped_people: usize,
        /// Agreement ids this batch promoted to `needs-human`.
        flagged: Vec<String>,
    },
    Failed(String),
}

fn consumed_path(store: &MemoryStore) -> std::path::PathBuf {
    store.paths.facts_queue.join("consumed.json")
}

fn failures_path(store: &MemoryStore) -> std::path::PathBuf {
    store.paths.facts_queue.join("failures.json")
}

pub fn read_consumed(store: &MemoryStore) -> Consumed {
    std::fs::read_to_string(consumed_path(store))
        .ok()
        .and_then(|text| Consumed::parse(&text).ok())
        .unwrap_or(Consumed {
            version: 1,
            consumed: BTreeMap::new(),
        })
}

fn to_reason(reason: FactsFailureReason) -> FailureReason {
    match reason {
        FactsFailureReason::QuickCategoryUnavailable => FailureReason::QuickCategoryUnavailable,
        FactsFailureReason::SandboxUnavailable => FailureReason::SandboxUnavailable,
        FactsFailureReason::ChildExit => FailureReason::ChildExit,
        FactsFailureReason::DeadlineExceeded => FailureReason::DeadlineExceeded,
        FactsFailureReason::InvalidExtraction => FailureReason::InvalidExtraction,
        FactsFailureReason::MemoryWriteLockExhausted => FailureReason::MemoryWriteLockExhausted,
        FactsFailureReason::ParentDirty => FailureReason::ParentDirty,
        FactsFailureReason::UnknownLiveness => FailureReason::UnknownLiveness,
        FactsFailureReason::PayloadEnvelopeOversize => FailureReason::PayloadEnvelopeOversize,
        FactsFailureReason::PayloadEntryOversize => FailureReason::PayloadEntryOversize,
        FactsFailureReason::SecretLikeContent => FailureReason::SecretLikeContent,
        FactsFailureReason::Other => FailureReason::Other,
    }
}

fn from_reason(reason: FailureReason) -> FactsFailureReason {
    match reason {
        FailureReason::QuickCategoryUnavailable => FactsFailureReason::QuickCategoryUnavailable,
        FailureReason::SandboxUnavailable => FactsFailureReason::SandboxUnavailable,
        FailureReason::ChildExit => FactsFailureReason::ChildExit,
        FailureReason::DeadlineExceeded => FactsFailureReason::DeadlineExceeded,
        FailureReason::InvalidExtraction => FactsFailureReason::InvalidExtraction,
        FailureReason::MemoryWriteLockExhausted => FactsFailureReason::MemoryWriteLockExhausted,
        FailureReason::ParentDirty => FactsFailureReason::ParentDirty,
        FailureReason::UnknownLiveness => FactsFailureReason::UnknownLiveness,
        FailureReason::PayloadEnvelopeOversize => FactsFailureReason::PayloadEnvelopeOversize,
        FailureReason::PayloadEntryOversize => FactsFailureReason::PayloadEntryOversize,
        FailureReason::SecretLikeContent => FactsFailureReason::SecretLikeContent,
        FailureReason::Other => FactsFailureReason::Other,
    }
}

pub fn read_failures(store: &MemoryStore) -> Vec<FailureRecord> {
    let Ok(text) = std::fs::read_to_string(failures_path(store)) else {
        return Vec::new();
    };
    let file = match parse_failures_file(&text) {
        Ok(file) => file,
        Err(error) => {
            crate::engine::warn(&format!("memory facts: {error}"));
            return Vec::new();
        }
    };
    file.entries
        .into_iter()
        .map(|record| FailureRecord {
            conversation_id: record.conversation_id,
            end_message_id: record.end_message_id,
            end_snapshot_line: usize::try_from(record.end_snapshot_line).unwrap_or(0),
            state: match record.state {
                FactsFailureState::Backoff => FailureState::Backoff,
                FactsFailureState::Parked => FailureState::Parked,
            },
            streak: u32::try_from(record.streak).unwrap_or(u32::MAX),
            first_failure_at: record.first_failure_at,
            last_failure_at: record.last_failure_at,
            last_reason: to_reason(record.last_reason),
            last_detail: record.last_detail,
            last_failure_id: record.last_failure_id,
            next_eligible_at: record.next_eligible_at,
            parked_at: record.parked_at,
        })
        .collect()
}

pub fn write_failures(store: &MemoryStore, records: &[FailureRecord]) -> Result<(), String> {
    let entries: Vec<FactsFailureRecord> = records
        .iter()
        .map(|record| FactsFailureRecord {
            conversation_id: record.conversation_id.clone(),
            end_message_id: record.end_message_id.clone(),
            end_snapshot_line: record.end_snapshot_line as u64,
            state: match record.state {
                FailureState::Backoff => FactsFailureState::Backoff,
                FailureState::Parked => FactsFailureState::Parked,
            },
            streak: u64::from(record.streak),
            first_failure_at: record.first_failure_at.clone(),
            last_failure_at: record.last_failure_at.clone(),
            last_reason: from_reason(record.last_reason),
            last_detail: record.last_detail.clone(),
            last_failure_id: record.last_failure_id.clone(),
            next_eligible_at: record.next_eligible_at.clone(),
            parked_at: record.parked_at.clone(),
        })
        .collect();
    write_atomic(
        &failures_path(store),
        render_failures_file(&entries, &now_iso()).as_bytes(),
    )
}

/// Why a session may not be extracted now, from its failure entry.
fn blocked(store: &MemoryStore, session: &str, now: &str) -> Option<String> {
    let records = read_failures(store);
    let record = records
        .iter()
        .find(|record| record.conversation_id == session)?;
    match record.state {
        FailureState::Parked => Some("parked after repeated failures".to_owned()),
        FailureState::Backoff => record
            .next_eligible_at
            .as_deref()
            .filter(|at| *at > now)
            .map(|at| format!("backing off until {at}")),
    }
}

/// Whether a model call failed because its provider refuses for now: rate limit, overload, or no
/// account available.
pub(crate) fn provider_refused(error: &str) -> bool {
    const UNAVAILABLE_STATUSES: [&str; 6] = ["429: ", "500: ", "502: ", "503: ", "504: ", "529: "];
    UNAVAILABLE_STATUSES
        .iter()
        .any(|status| error.starts_with(status) || error.contains(&format!(": {status}")))
        // `maho_ai::utils::provider_retry`: a retry-after longer than the client waits.
        || (error.contains("Server requested ") && error.contains("s retry delay"))
}

/// The reason a failed model call is recorded under: a provider that refuses for now (rate limit,
/// overload, no account available) or a call that never answers is an unavailable model, which
/// backs off without parking; anything else is a plain failure.
fn model_failure_reason(error: &str) -> FailureReason {
    if error.starts_with(crate::sandbox::UNAVAILABLE_REASON) {
        return FailureReason::SandboxUnavailable;
    }
    let unavailable = provider_refused(error)
        || error.contains("timed out")
        || error.contains("did not answer within");
    if unavailable {
        FailureReason::QuickCategoryUnavailable
    } else {
        FailureReason::Other
    }
}

fn record_failure(store: &MemoryStore, session: &str, reason: FailureReason, detail: &str) {
    let records = apply_failure(&ApplyFailureInput {
        entries: read_failures(store),
        targets: vec![FailureTarget {
            conversation_id: session.to_owned(),
            end_message_id: FAILURE_RANGE.to_owned(),
            end_snapshot_line: 0,
        }],
        failure_id: crate::random_ids::random_uuid(),
        reason,
        detail: Some(detail.to_owned()),
        now: now_iso(),
    });
    if let Err(error) = write_failures(store, &records) {
        crate::engine::warn(&format!("memory facts: {error}"));
    }
}

/// The conversation text after the session's watermark, and the id the watermark moves to.
pub fn pending_transcript(
    store: &MemoryStore,
    session: &str,
    entries: &[Value],
) -> Option<(String, String)> {
    pending_turns(store, session, entries).map(|(turns, last)| (render_turns(&turns), last))
}

/// The turns after the session's watermark that fit one extraction, and the id the watermark
/// moves to.
fn pending_turns(
    store: &MemoryStore,
    session: &str,
    entries: &[Value],
) -> Option<(Vec<crate::engine::Turn>, String)> {
    let consumed = read_consumed(store);
    let start = consumed
        .consumed
        .get(session)
        .and_then(|mark| {
            entries.iter().position(|entry| {
                entry.get("id").and_then(Value::as_str) == Some(mark.end_message_id.as_str())
            })
        })
        .map_or(0, |index| index + 1);
    let fresh = &entries[start.min(entries.len())..];
    let turns = conversation_turns(fresh);
    let last = turns.last()?.id.clone();
    let kept = newest_within(&turns, MAX_TRANSCRIPT_CHARS);
    (!kept.is_empty()).then_some((kept, last))
}

/// Turns rendered with their message ids, so agreement lines can cite the user message.
fn render_turns_with_ids(turns: &[crate::engine::Turn]) -> String {
    turns
        .iter()
        .map(|turn| format!("[{} {}]\n{}\n", turn.role, turn.id, turn.text.trim_end()))
        .collect::<Vec<_>>()
        .join("\n")
}

fn person_slug(book: &crate::people_store::PeopleBook, name: &str) -> (String, bool) {
    if let Some(person) = book.find_by_name(name) {
        return (person.slug.clone(), false);
    }
    (crate::engine::safe_form(name), true)
}

fn new_person(slug: &str, name: &str, aliases: &[String]) -> Person {
    let aliases = serde_json::to_string(aliases).unwrap_or_else(|_| "[]".to_owned());
    let card =
        format!("---\ndescription: Person - {name}\nkind: person\naliases: {aliases}\n---\n");
    let observations = format!("---\ndescription: Observations - {name}\n---\n## Explicit\n\n");
    Person::parse(slug, &card, &observations)
}

/// What [`apply_records`] committed: the sha, facts applied, person records dropped, and the
/// agreement changes.
type Applied = (
    Option<String>,
    usize,
    usize,
    crate::agreements::AgentApplied,
);

/// `path` was not among the files that were read, so nothing may be there to write over: whatever
/// is there now could not be read a moment ago.
fn ensure_absent(repo: &std::path::Path, path: &str) -> Result<(), String> {
    match crate::engine::read_if_there(&repo.join(path))? {
        None => Ok(()),
        Some(_) => Err(format!("{path}: the file was not readable as UTF-8 text")),
    }
}

/// Write the records and commit them; the caller already holds the writer lock.
fn apply_records(
    store: &MemoryStore,
    config: &EngineConfig,
    session: &str,
    records: &[FactsExtractionRecord],
    batch_id: &str,
    agreements: Option<(
        &[crate::agreements::AgentRecord],
        crate::agreements::AgentLimits,
    )>,
) -> Result<Applied, String> {
    let repo = &store.paths.repo;
    let provenance = format!(
        " (source: conversation {}, not a user decision)",
        session.chars().take(8).collect::<String>()
    );
    let mut months: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    let mut people_records = Vec::new();
    for record in records {
        let text = crate::redact::redact_secret_like_material(record.text());
        match record.person() {
            None => months
                .entry(crate::facts_note::facts_note_path(record.date()))
                .or_default()
                .push((record.date().to_owned(), format!("{text}{provenance}"))),
            Some(person) => people_records.push((person.clone(), record.date().to_owned(), text)),
        }
    }
    let people_on = config.flag("/people/enabled", false);
    let dropped = if people_on { 0 } else { people_records.len() };
    let mut writes: BTreeMap<String, String> = BTreeMap::new();
    let mut applied = 0usize;
    for (path, lines) in &months {
        let existing = crate::engine::text_if_there(&repo.join(path))?;
        let rendered = crate::facts_note::render_facts_note(existing.as_deref(), path, lines)
            .map_err(|error| format!("{path}: {error}"))?;
        applied += lines.len();
        writes.insert(path.clone(), rendered);
    }
    if people_on && !people_records.is_empty() {
        let files: Vec<(String, String)> = store
            .working_files()
            .into_iter()
            .filter(|(path, _)| path.starts_with("people/"))
            .collect();
        let read: BTreeSet<String> = files.iter().map(|(path, _)| path.clone()).collect();
        let mut book = crate::people_store::book_from_files(files);
        let policy = crate::reflection::DreamPolicy {
            version: 1,
            people: crate::reflection::DreamPeoplePolicy {
                enabled: true,
                max_entries: usize::try_from(config.number("/people/max_entries", 40))
                    .unwrap_or(40),
                max_entry_chars: usize::try_from(config.number("/people/max_entry_chars", 200))
                    .unwrap_or(200),
            },
        };
        let mut touched = BTreeSet::new();
        for (person, date, text) in &people_records {
            let (slug, unknown) = person_slug(&book, &person.name);
            if unknown {
                book.insert(new_person(&slug, &person.name, &person.aliases));
            }
            let observation = Observation::new(date.clone(), text.clone());
            if let Ok(crate::people_store::WriteOutcome::Appended { .. }) =
                book.append_observation(&slug, "Explicit", observation, &policy)
            {
                applied += 1;
                touched.insert(slug);
            }
        }
        for (path, content) in book.render_files() {
            let slug = path.split('/').nth(1).unwrap_or_default();
            if touched.contains(slug) {
                if !read.contains(&path) {
                    ensure_absent(repo, &path)?;
                }
                writes.insert(path, content);
            }
        }
    }
    let mut agreement_changes = crate::agreements::AgentApplied::default();
    if let Some((agent_records, limits)) = agreements
        && !agent_records.is_empty()
    {
        let mut book = crate::engine::text_if_there(&repo.join(AGREEMENTS_PATH))?
            .map(|text| crate::agreements::Agreements::parse(&text))
            .unwrap_or_default();
        if book.description.is_none() {
            book.description = Some(AGREEMENTS_DESCRIPTION.to_owned());
        }
        agreement_changes = book.apply_agent(agent_records, limits);
        if agreement_changes.changed() {
            writes.insert(AGREEMENTS_PATH.to_owned(), book.render());
        }
    }
    if writes.is_empty() {
        return Ok((None, applied, dropped, agreement_changes));
    }
    let paths: BTreeSet<String> = writes.keys().cloned().collect();
    let snapshot = snapshot_files(repo, &paths)?;
    let written = writes.iter().try_for_each(|(path, content)| {
        let target = repo.join(path);
        target
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(&target, content))
            .map_err(|error| format!("{path}: {error}"))
    });
    let paths: Vec<String> = paths.into_iter().collect();
    let mut message =
        crate::facts_commit::commit_message(batch_id, applied, &[], &agreement_changes.evicted);
    if agreement_changes.changed() {
        message = message.replacen(
            "\n\n",
            &format!("\n\n{}\n\n", agreement_changes.summary()),
            1,
        );
    }
    let committed = written.and_then(|()| store.commit_paths(&paths, &message));
    match committed {
        Ok(sha) => Ok((sha, applied, dropped, agreement_changes)),
        Err(error) => {
            restore_snapshot(repo, &snapshot);
            Err(error)
        }
    }
}

/// Records written by [`apply_chosen_records`]: the commit, if one was made, and its paths.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChosenRecordsApplied {
    pub sha: Option<String>,
    pub affected_paths: Vec<String>,
}

/// Writes records someone already chose (the onboarding tour's memory step) in one commit,
/// taking the writer lock itself; the provenance names `session`.
///
/// # Errors
/// The writer lock could not be taken, or the write or commit failed (nothing is left behind).
pub fn apply_chosen_records(
    store: &MemoryStore,
    config: &EngineConfig,
    session: &str,
    records: &[FactsExtractionRecord],
) -> Result<ChosenRecordsApplied, String> {
    let batch_id = crate::random_ids::random_uuid();
    let (sha, _applied, _dropped, _agreements) = store
        .writer_lock("memory-onboarding")
        .and_then(|_guard| apply_records(store, config, session, records, &batch_id, None))?;
    let Some(sha) = sha else {
        return Ok(ChosenRecordsApplied::default());
    };
    let listed = store.git_ok(
        &store.paths.repo,
        &[
            "diff-tree",
            "--no-commit-id",
            "--name-only",
            "-r",
            sha.as_str(),
        ],
    )?;
    store.push_in_background(config);
    Ok(ChosenRecordsApplied {
        affected_paths: listed
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect(),
        sha: Some(sha),
    })
}

fn receipt(store: &MemoryStore, batch_id: &str, trigger: &str, outcome: &FactsOutcome) {
    let (event, detail, sha) = match outcome {
        FactsOutcome::Committed {
            sha,
            applied,
            dropped_people,
            ..
        } => (
            ReceiptEvent::Committed,
            format!("applied {applied}, dropped {dropped_people} person record(s)"),
            Some(sha.clone()),
        ),
        FactsOutcome::NoFacts => (ReceiptEvent::NoChange, "applied 0".to_owned(), None),
        FactsOutcome::Failed(error) => (ReceiptEvent::Failed, error.clone(), None),
        FactsOutcome::Skipped(reason) => (ReceiptEvent::NoChange, reason.clone(), None),
    };
    let mut line = Receipt::new(
        ReceiptKind::Facts {
            kind: "facts".to_owned(),
            batch_id: batch_id.to_owned(),
            trigger: trigger.to_owned(),
        },
        event,
        &now_iso(),
        &crate::host_identity::hostname(),
        std::process::id(),
    )
    .with_detail(&detail);
    if let Some(sha) = sha {
        line = line.with_sha(sha);
    }
    store.append_receipt(&line);
}

/// Where a session's entries are written for a detached extraction.
pub fn snapshot_path(store: &MemoryStore, session: &str) -> std::path::PathBuf {
    store.paths.facts_queue.join("pending").join(format!(
        "{}.jsonl",
        crate::ledger::sanitize_session_filename(session)
    ))
}

/// At shutdown: when the session has unextracted conversation, write its entries in the session
/// file format for a detached `run-lane --facts-session` and return the file (§7.1).
pub fn prepare_detached(
    store: &MemoryStore,
    config: &EngineConfig,
    session: &str,
    entries: &[Value],
    permissions: &maho_ext_api::ChildPermissions,
) -> Result<Option<std::path::PathBuf>, String> {
    if !config.flag("/facts/enabled", true) || pending_transcript(store, session, entries).is_none()
    {
        return Ok(None);
    }
    let mut text = serde_json::json!({
        "type": "session",
        "id": session,
        "permissions": permissions,
    })
    .to_string();
    text.push('\n');
    for entry in entries {
        text.push_str(&entry.to_string());
        text.push('\n');
    }
    let path = snapshot_path(store, session);
    write_atomic(&path, text.as_bytes())?;
    Ok(Some(path))
}

/// Run the extraction a shutdown handed off, then remove the snapshot (§7.1).
pub async fn run_detached(
    store: &MemoryStore,
    config: &EngineConfig,
    snapshot: &std::path::Path,
    model: &dyn TextModel,
) -> Result<FactsOutcome, String> {
    let (session, entries) = crate::engine::read_session_file(snapshot)
        .ok_or_else(|| format!("{}: not a session file", snapshot.display()))?;
    let outcome = extract(
        store,
        config,
        &session,
        entries,
        model,
        "shutdown",
        DETACHED_LOCK_WAIT,
    )
    .await;
    if snapshot.starts_with(store.paths.facts_queue.join("pending")) {
        let _ignored = std::fs::remove_file(snapshot);
    }
    Ok(outcome)
}

impl FactsOutcome {
    /// One line for `run-lane` output.
    pub fn line(&self) -> String {
        match self {
            Self::Skipped(reason) => format!("facts skipped: {reason}"),
            Self::NoFacts => "facts no_changes".to_owned(),
            Self::Committed {
                sha,
                applied,
                dropped_people,
                ..
            } => format!(
                "facts committed {} ({applied} applied, {dropped_people} person record(s) dropped)",
                sha.chars().take(8).collect::<String>()
            ),
            Self::Failed(error) => format!("facts failed: {error}"),
        }
    }
}

/// The permissions of the session that left `snapshot`, which a lane of another session must keep
/// when it runs it. `None` for a snapshot without them.
pub fn snapshot_permissions(snapshot: &std::path::Path) -> Option<maho_ext_api::ChildPermissions> {
    let text = std::fs::read_to_string(snapshot).ok()?;
    let mut header: Value = serde_json::from_str(text.lines().next()?).ok()?;
    serde_json::from_value(header.get_mut("permissions")?.take()).ok()
}

/// What an extraction read before its model call. `_running` is the facts-runs lock, held from
/// before the reads until the writes after the call are done.
struct Prepared {
    _running: crate::engine::WriterGuard,
    turns: Vec<crate::engine::Turn>,
    last_id: String,
    limits: Option<crate::agreements::AgentLimits>,
    known: Option<crate::agreements::Agreements>,
    batch_id: String,
}

/// The reads before the model call: the facts-runs lock, the backoff check, the pending turns and
/// the prompt. `Err` is the outcome when the extraction does not run.
fn prepare(
    store: &MemoryStore,
    config: &EngineConfig,
    session: &str,
    entries: &[Value],
    lock_wait: Duration,
) -> Result<(Prepared, String, String), FactsOutcome> {
    let lock = crate::locks::facts_runs_lock_path(&store.paths.locks);
    let Ok(running) = crate::engine::acquire_lock(&lock, "memory-facts-run", lock_wait) else {
        return Err(FactsOutcome::Skipped(
            "another facts extraction is running".to_owned(),
        ));
    };
    let now = now_iso();
    if let Some(reason) = blocked(store, session, &now) {
        return Err(FactsOutcome::Skipped(reason));
    }
    let Some((turns, last_id)) = pending_turns(store, session, entries) else {
        return Err(FactsOutcome::Skipped("no new conversation".to_owned()));
    };
    let suppressions = match crate::owner_requests::Suppressions::load(store) {
        Ok(suppressions) => suppressions,
        Err(error) => {
            crate::engine::warn(&format!(
                "memory facts: skipped, the owner suppressions cannot be read: {error}"
            ));
            return Err(FactsOutcome::Skipped(
                "the owner suppressions cannot be read".to_owned(),
            ));
        }
    };
    let limits = agreement_limits(config);
    let known = limits.map(|_| read_agreements(store));
    let batch_id = crate::random_ids::random_uuid();
    let today = now.get(..10).unwrap_or(&now).to_owned();
    let (system, user) = match &known {
        Some(known) => (
            format!("{EXTRACTION_PROMPT}{AGREEMENT_PROMPT}"),
            format!(
                "Today is {today}. The conversation id is {session}.\n\n{}\n\nConversation:\n\n{}",
                known_agreements(known),
                suppressions.strip(&render_turns_with_ids(&turns))
            ),
        ),
        None => (
            EXTRACTION_PROMPT.to_owned(),
            format!(
                "Today is {today}.\n\nConversation:\n\n{}",
                suppressions.strip(&render_turns(&turns))
            ),
        ),
    };
    Ok((
        Prepared {
            _running: running,
            turns,
            last_id,
            limits,
            known,
            batch_id,
        },
        system,
        user,
    ))
}

/// The writes after the model call: the records under the writer lock, the watermark, the failure
/// file and the receipts; the facts-runs lock in `prepared` is released last.
fn finish(
    store: &MemoryStore,
    config: &EngineConfig,
    session: &str,
    entry_count: usize,
    trigger: &str,
    prepared: Prepared,
    reply: Result<String, String>,
) -> FactsOutcome {
    let Prepared {
        _running,
        turns,
        last_id,
        limits,
        known,
        batch_id,
    } = prepared;
    let mut agreement_notes = Vec::new();
    let reply = reply.map(|reply| {
        let (facts, lines) = crate::facts_extraction::split_agreement_lines(&reply);
        let records = match &known {
            Some(known) => {
                let ids: BTreeSet<String> =
                    known.entries.iter().map(|entry| entry.id.clone()).collect();
                let users: BTreeSet<String> = turns
                    .iter()
                    .filter(|turn| turn.role == "user")
                    .map(|turn| turn.id.clone())
                    .collect();
                let (records, _accepted, rejected) =
                    crate::facts_extraction::accept_agreement_lines(&lines, &ids, &users);
                agreement_notes.extend(rejected);
                records
            }
            None => Vec::new(),
        };
        (facts, records)
    });
    let outcome = match reply {
        Err(error) => {
            record_failure(store, session, model_failure_reason(&error), &error);
            FactsOutcome::Failed(error)
        }
        Ok((reply, agreement_records)) => match parse_facts_extraction_jsonl(&reply) {
            Err(error) => {
                record_failure(
                    store,
                    session,
                    FailureReason::InvalidExtraction,
                    &error.message,
                );
                FactsOutcome::Failed(format!("invalid output: {}", error.message))
            }
            Ok(mut records) => {
                records.truncate(MAX_RECORDS);
                let applied = store.writer_lock("memory-facts").and_then(|_guard| {
                    let suppressions =
                        crate::owner_requests::Suppressions::load(store).map_err(|error| {
                            format!("the owner suppressions cannot be read: {error}")
                        })?;
                    records.retain(|record| !suppressions.withholds(record.text()));
                    let agreements = limits.map(|limits| {
                        let allowed: Vec<crate::agreements::AgentRecord> = agreement_records
                            .iter()
                            .filter(|record| {
                                !record
                                    .text()
                                    .is_some_and(|text| suppressions.withholds(text))
                            })
                            .cloned()
                            .collect();
                        (allowed, limits)
                    });
                    apply_records(
                        store,
                        config,
                        session,
                        &records,
                        &batch_id,
                        agreements
                            .as_ref()
                            .map(|(allowed, limits)| (allowed.as_slice(), *limits)),
                    )
                });
                match applied {
                    Err(error) => {
                        let reason = if error.starts_with("memory is busy") {
                            FailureReason::MemoryWriteLockExhausted
                        } else {
                            FailureReason::Other
                        };
                        record_failure(store, session, reason, &error);
                        FactsOutcome::Failed(error)
                    }
                    Ok((sha, applied, dropped_people, agreements)) => {
                        agreement_notes.extend(agreements.notes.iter().cloned());
                        if !agreements.flagged.is_empty() {
                            agreement_notes.push(format!(
                                "agreements flagged for the person: {}",
                                agreements.flagged.join(", ")
                            ));
                        }
                        let mut consumed = read_consumed(store);
                        consumed.consumed.insert(
                            session.to_owned(),
                            ConsumedMark {
                                end_message_id: last_id,
                                end_snapshot_line: entry_count,
                                consumed_at: now_iso(),
                            },
                        );
                        let advanced = consumed
                            .render()
                            .map_err(|error| error.to_string())
                            .and_then(|text| write_atomic(&consumed_path(store), text.as_bytes()));
                        if let Err(error) = advanced {
                            crate::engine::warn(&format!("memory facts watermark: {error}"));
                        }
                        let cleared = clear_for_retry(
                            &read_failures(store),
                            &FailureFilter {
                                conversation_id: Some(session.to_owned()),
                                end_message_id: None,
                            },
                        );
                        if let Err(error) = write_failures(store, &cleared) {
                            crate::engine::warn(&format!("memory facts: {error}"));
                        }
                        match sha {
                            Some(sha) => {
                                store.push_in_background(config);
                                FactsOutcome::Committed {
                                    sha,
                                    applied,
                                    dropped_people,
                                    flagged: agreements.flagged,
                                }
                            }
                            None => FactsOutcome::NoFacts,
                        }
                    }
                }
            }
        },
    };
    receipt(store, &batch_id, trigger, &outcome);
    if !agreement_notes.is_empty() {
        store.append_receipt(
            &Receipt::new(
                ReceiptKind::Facts {
                    kind: "facts".to_owned(),
                    batch_id: batch_id.clone(),
                    trigger: trigger.to_owned(),
                },
                ReceiptEvent::NoChange,
                &now_iso(),
                &crate::host_identity::hostname(),
                std::process::id(),
            )
            .with_detail(&format!("agreements: {}", agreement_notes.join("; "))),
        );
    }
    outcome
}

/// Run `work` on tokio's blocking pool and hand back its result, re-raising a panic as the inline
/// call would have.
pub(crate) async fn off_runtime<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    match tokio::task::spawn_blocking(work).await {
        Ok(value) => value,
        Err(error) => std::panic::resume_unwind(error.into_panic()),
    }
}

/// The entries an extraction reads, and how many the session's history held when they were read:
/// the `end_snapshot_line` its watermark records.
#[derive(Clone, Debug, PartialEq)]
pub struct Conversation {
    pub entries: Vec<Value>,
    pub history_len: usize,
}

impl From<Vec<Value>> for Conversation {
    /// A whole history.
    fn from(entries: Vec<Value>) -> Self {
        Self {
            history_len: entries.len(),
            entries,
        }
    }
}

/// One extraction for `session` (§7.2-§7.4).
pub async fn extract(
    store: &MemoryStore,
    config: &EngineConfig,
    session: &str,
    conversation: impl Into<Conversation>,
    model: &dyn TextModel,
    trigger: &str,
    lock_wait: Duration,
) -> FactsOutcome {
    // PERF-DIVERGENCE(memory-engine.md §7.2-§7.4): the spec runs the extraction as one call on the
    // event loop; here the lock waits, file reads, git and writes before and after the model call
    // run on tokio's blocking pool, so the current-thread runtime keeps drawing the TUI while the
    // settle extraction works. The facts-runs lock is still taken first, held across the model
    // call, and released after the receipts; the writer lock is still taken only after the call.
    let Conversation {
        entries,
        history_len: entry_count,
    } = conversation.into();
    let prepared = {
        let (store, config, session) = (store.clone(), config.clone(), session.to_owned());
        off_runtime(move || prepare(&store, &config, &session, &entries, lock_wait)).await
    };
    let (prepared, system, user) = match prepared {
        Ok(prepared) => prepared,
        Err(outcome) => return outcome,
    };
    let reply = tokio::time::timeout(MODEL_TIMEOUT, model.complete(system, user))
        .await
        .unwrap_or_else(|_| Err("the extraction model did not answer within 120s".to_owned()));
    let (store, config, session, trigger) = (
        store.clone(),
        config.clone(),
        session.to_owned(),
        trigger.to_owned(),
    );
    off_runtime(move || {
        finish(
            &store,
            &config,
            &session,
            entry_count,
            &trigger,
            prepared,
            reply,
        )
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_refusals_and_silence_count_as_an_unavailable_model() {
        for error in [
            r#"503: {"message":"no available accounts for this model"}"#,
            "429: rate limited",
            "Server requested 298s retry delay (max: 60s). every account is rate-limited",
            "the extraction child exited with an error: 503: {\"message\":\"overloaded\"}",
            "the extraction child timed out",
            "the extraction model did not answer within 120s",
        ] {
            assert_eq!(
                model_failure_reason(error),
                FailureReason::QuickCategoryUnavailable,
                "{error}"
            );
        }
        for error in [
            "400: bad request",
            "the extraction child exited with an error",
            "no such file",
        ] {
            assert_eq!(model_failure_reason(error), FailureReason::Other, "{error}");
        }
    }

    struct Fixed(String);

    impl TextModel for Fixed {
        fn complete(&self, _system: String, _user: String) -> ModelFuture {
            let reply = self.0.clone();
            Box::pin(async move { Ok(reply) })
        }
    }

    fn store(dir: &std::path::Path) -> MemoryStore {
        let store = MemoryStore::new(dir, "proj-12345678");
        store.open().expect("open");
        store
    }

    fn conversation() -> Vec<Value> {
        vec![
            serde_json::json!({"type": "message", "id": "m1", "message": {"role": "user", "content": "We build with zig cc and deploy on Fridays."}}),
            serde_json::json!({"type": "message", "id": "m2", "message": {"role": "assistant", "content": [{"type": "text", "text": "Noted."}]}}),
        ]
    }

    fn commits(store: &MemoryStore) -> String {
        store
            .git_ok(&store.paths.repo, &["rev-list", "--count", "HEAD"])
            .expect("count")
            .trim()
            .to_owned()
    }

    #[tokio::test]
    async fn two_project_records_land_in_one_commit_and_advance_the_watermark() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let reply = "{\"scope\":\"project\",\"text\":\"Builds use zig cc\",\"date\":\"2026-11-03\"}\n{\"scope\":\"project\",\"text\":\"Deploys happen on Fridays\",\"date\":\"2026-11-03\"}\n";
        let outcome = extract(
            &store,
            &EngineConfig::default(),
            "session-abcdef123",
            conversation(),
            &Fixed(reply.to_owned()),
            "settle",
            Duration::ZERO,
        )
        .await;
        assert!(
            matches!(outcome, FactsOutcome::Committed { applied: 2, .. }),
            "{outcome:?}"
        );
        assert_eq!(commits(&store), "2");
        let subject = store
            .git_ok(&store.paths.repo, &["log", "-1", "--format=%s"])
            .expect("log");
        assert_eq!(subject.trim(), "chore(facts): extract 2 facts");
        let note =
            std::fs::read_to_string(store.paths.repo.join("notes/facts/2026-11.md")).expect("note");
        let facts = crate::records::FactFile::parse(&note).facts;
        assert_eq!(facts.len(), 2);
        assert!(facts.iter().all(crate::records::Fact::is_unconfirmed));
        assert!(note.contains("conversation session-"));
        assert_eq!(
            read_consumed(&store).consumed["session-abcdef123"].end_message_id,
            "m2"
        );
        let again = extract(
            &store,
            &EngineConfig::default(),
            "session-abcdef123",
            conversation(),
            &Fixed(reply.to_owned()),
            "settle",
            Duration::ZERO,
        )
        .await;
        assert!(matches!(again, FactsOutcome::Skipped(_)));
    }

    #[tokio::test]
    async fn a_file_that_is_not_utf8_is_never_replaced() {
        let utf16 = b"\xff\xfe\x00\xac\x0a\x00";
        let fact =
            "{\"scope\":\"project\",\"text\":\"Builds use zig cc\",\"date\":\"2026-11-03\"}\n";
        for (path, reply) in [
            ("notes/facts/2026-11.md", fact),
            (AGREEMENTS_PATH, NEW_AGREEMENT),
        ] {
            let dir = tempfile::tempdir().expect("dir");
            let store = store(dir.path());
            write_atomic(&store.paths.repo.join(path), utf16).expect("write");
            let config = EngineConfig::default();
            let outcome = run(&store, &config, "s-a", &Capture::new(reply)).await;
            assert!(
                !matches!(outcome, FactsOutcome::Committed { .. }),
                "{path}: {outcome:?}"
            );
            let kept = std::fs::read(store.paths.repo.join(path)).expect("read");
            assert_eq!(kept, utf16, "{path}");
        }
    }

    #[test]
    fn a_file_that_was_not_read_is_not_written_over() {
        let dir = tempfile::tempdir().expect("dir");
        ensure_absent(dir.path(), "people/dana/card.md").expect("nothing there");
        // It became readable after the read that left it out.
        write_atomic(&dir.path().join("people/dana/card.md"), b"mine\n").expect("write");
        ensure_absent(dir.path(), "people/dana/card.md").expect_err("a file is there");
    }

    struct ReplyChild(&'static str);

    impl crate::reflection_lane::ReflectionChild for ReplyChild {
        fn run(
            &self,
            launch: &crate::reflection_lane::ChildLaunch,
        ) -> crate::reflection_lane::ChildExit {
            assert!(launch.args.iter().any(|arg| arg == "--no-tools"));
            assert!(
                launch
                    .env
                    .iter()
                    .any(|(key, value)| key == crate::engine::LANE_ENV && value == "facts")
            );
            let instructions = launch
                .args
                .iter()
                .position(|arg| arg == "--append-system-prompt")
                .and_then(|index| launch.args.get(index + 1))
                .expect("instructions file");
            assert!(std::path::Path::new(instructions).is_file());
            std::fs::write(&launch.output, self.0).expect("reply");
            crate::reflection_lane::ChildExit::Exited { success: true }
        }
    }

    #[tokio::test]
    async fn a_shutdown_hand_off_applies_records_through_the_child() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let config = EngineConfig::default();
        let snapshot = prepare_detached(
            &store,
            &config,
            "session-detached",
            &conversation(),
            &maho_ext_api::ChildPermissions::default(),
        )
        .expect("prepare")
        .expect("pending conversation");
        let model = ProcessModel {
            child: std::sync::Arc::new(ReplyChild(
                "{\"scope\":\"project\",\"text\":\"Builds use zig cc\",\"date\":\"2026-11-03\"}\n",
            )),
            models: vec!["provider/model".to_owned()],
            work_dir: dir.path().join("work"),
            cwd: dir.path().to_path_buf(),
            memory_root: store.memory_root(),
            sandbox: crate::sandbox::SandboxMode::Off,
        };
        let outcome = run_detached(&store, &config, &snapshot, &model)
            .await
            .expect("run");
        assert!(
            matches!(outcome, FactsOutcome::Committed { applied: 1, .. }),
            "{outcome:?}"
        );
        assert!(store.paths.repo.join("notes/facts/2026-11.md").is_file());
        assert!(!snapshot.exists());
        assert_eq!(
            prepare_detached(
                &store,
                &config,
                "session-detached",
                &conversation(),
                &maho_ext_api::ChildPermissions::default()
            )
            .expect("prepare"),
            None
        );
    }

    /// Refuses `acme/a` with a 503 and answers with the model it ran on.
    struct RefusingChild;

    impl crate::reflection_lane::ReflectionChild for RefusingChild {
        fn run(
            &self,
            launch: &crate::reflection_lane::ChildLaunch,
        ) -> crate::reflection_lane::ChildExit {
            assert_eq!(launch.args[0], "--model");
            let success = launch.args[1] != "acme/a";
            std::fs::write(&launch.log, "503: no available accounts\n").expect("log");
            std::fs::write(&launch.output, &launch.args[1]).expect("reply");
            crate::reflection_lane::ChildExit::Exited { success }
        }
    }

    #[tokio::test]
    async fn a_refused_extraction_model_gives_way_to_the_next() {
        for (models, expected) in [
            (vec!["acme/a", "acme/b"], Ok("acme/b".to_owned())),
            (
                vec!["acme/a"],
                Err(
                    "the extraction child exited with an error: 503: no available accounts"
                        .to_owned(),
                ),
            ),
        ] {
            let dir = tempfile::tempdir().expect("dir");
            let model = ProcessModel {
                child: std::sync::Arc::new(RefusingChild),
                models: models.into_iter().map(str::to_owned).collect(),
                work_dir: dir.path().join("work"),
                cwd: dir.path().to_path_buf(),
                memory_root: dir.path().to_path_buf(),
                sandbox: crate::sandbox::SandboxMode::Off,
            };
            assert_eq!(
                model.complete("system".to_owned(), "user".to_owned()).await,
                expected
            );
        }
    }

    struct Capture {
        reply: String,
        seen: Mutex<Vec<(String, String)>>,
    }

    impl Capture {
        fn new(reply: &str) -> Self {
            Self {
                reply: reply.to_owned(),
                seen: Mutex::default(),
            }
        }

        fn last(&self) -> (String, String) {
            self.seen
                .lock()
                .expect("seen")
                .last()
                .cloned()
                .expect("a call")
        }
    }

    impl TextModel for Capture {
        fn complete(&self, system: String, user: String) -> ModelFuture {
            self.seen.lock().expect("seen").push((system, user));
            let reply = self.reply.clone();
            Box::pin(async move { Ok(reply) })
        }
    }

    const NEW_AGREEMENT: &str = "{\"record\":\"record_agreement\",\"action\":\"new\",\"applies\":\"project\",\"text\":\"Deploy only on Fridays\",\"date\":\"2026-11-03\",\"source\":{\"sessionId\":\"s-a\",\"messageId\":\"m1\"}}\n";

    async fn run(
        store: &MemoryStore,
        config: &EngineConfig,
        session: &str,
        model: &dyn TextModel,
    ) -> FactsOutcome {
        extract(
            store,
            config,
            session,
            conversation(),
            model,
            "settle",
            Duration::ZERO,
        )
        .await
    }

    #[tokio::test]
    async fn a_new_agreement_line_lands_in_the_facts_commit_and_a_replay_changes_nothing() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let config = EngineConfig::default();
        let model = Capture::new(NEW_AGREEMENT);
        let outcome = run(&store, &config, "s-a", &model).await;
        assert!(
            matches!(outcome, FactsOutcome::Committed { .. }),
            "{outcome:?}"
        );
        let (system, user) = model.last();
        assert!(system.contains("record_agreement"));
        assert!(user.contains("[user m1]"));
        let text =
            std::fs::read_to_string(store.paths.repo.join(AGREEMENTS_PATH)).expect("agreements");
        let book = crate::agreements::Agreements::parse(&text);
        assert_eq!(book.entries.len(), 1);
        assert_eq!(
            (book.entries[0].by.as_str(), book.entries[0].breaks),
            ("agent", 1)
        );
        assert_eq!(book.entries[0].history.len(), 1);
        let body = store
            .git_ok(&store.paths.repo, &["log", "-1", "--format=%B"])
            .expect("log");
        assert!(body.contains("Agreements: 1 added"), "{body}");
        let head = store.head();
        let replay = run(&store, &config, "s-b", &Capture::new(NEW_AGREEMENT)).await;
        assert_eq!(replay, FactsOutcome::NoFacts);
        assert_eq!(store.head(), head);
    }

    #[tokio::test]
    async fn an_agreement_that_reaches_the_threshold_is_reported_as_flagged() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let view = serde_json::json!({"memory": {"agreements": {"needs_human_threshold": 1}}});
        let config = EngineConfig::for_identity(&view, &store.identity);
        let outcome = run(&store, &config, "s-a", &Capture::new(NEW_AGREEMENT)).await;
        let flagged = match outcome {
            FactsOutcome::Committed { flagged, .. } => flagged,
            other => panic!("expected a commit, got {other:?}"),
        };
        let text =
            std::fs::read_to_string(store.paths.repo.join(AGREEMENTS_PATH)).expect("agreements");
        let book = crate::agreements::Agreements::parse(&text);
        assert_eq!(flagged, vec![book.entries[0].id.clone()]);
        assert_eq!(book.entries[0].status, "needs-human");
    }

    #[tokio::test]
    async fn an_unknown_reaffirm_is_rejected_while_the_facts_still_apply() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let reply = "{\"scope\":\"project\",\"text\":\"Builds use zig cc\",\"date\":\"2026-11-03\"}\n{\"record\":\"record_agreement\",\"action\":\"reaffirm\",\"id\":\"ffffffffffff\",\"date\":\"2026-11-03\",\"source\":{\"sessionId\":\"s-a\",\"messageId\":\"m1\"}}\n";
        let outcome = run(
            &store,
            &EngineConfig::default(),
            "s-a",
            &Capture::new(reply),
        )
        .await;
        assert!(
            matches!(outcome, FactsOutcome::Committed { applied: 1, .. }),
            "{outcome:?}"
        );
        assert!(!store.paths.repo.join(AGREEMENTS_PATH).exists());
        let receipts =
            std::fs::read_to_string(crate::receipts::receipts_path(&store.paths.runtime))
                .expect("receipts");
        assert!(
            receipts.contains("not one of the listed agreements"),
            "{receipts}"
        );
    }

    #[tokio::test]
    async fn agreements_off_lists_none_and_ignores_agreement_lines() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let view = serde_json::json!({"memory": {"agreements": {"enabled": false}}});
        let config = EngineConfig::for_identity(&view, &store.identity);
        let model = Capture::new(NEW_AGREEMENT);
        let outcome = run(&store, &config, "s-a", &model).await;
        assert_eq!(outcome, FactsOutcome::NoFacts);
        let (system, user) = model.last();
        assert!(!system.contains("record_agreement"));
        assert!(!user.contains("Known agreements"));
        assert!(!store.paths.repo.join(AGREEMENTS_PATH).exists());
    }

    #[tokio::test]
    async fn invalid_output_writes_nothing_and_keeps_the_watermark() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let outcome = extract(
            &store,
            &EngineConfig::default(),
            "s2",
            conversation(),
            &Fixed("not json at all".to_owned()),
            "settle",
            Duration::ZERO,
        )
        .await;
        assert!(matches!(outcome, FactsOutcome::Failed(_)));
        assert_eq!(commits(&store), "1");
        assert!(!store.paths.repo.join("notes/facts").exists());
        assert!(!read_consumed(&store).consumed.contains_key("s2"));
        assert_eq!(read_failures(&store).len(), 1);
    }

    #[tokio::test]
    async fn o8_suppressed_lines_are_never_recorded_until_the_owner_reteaches_them() {
        // Given the owner forgot "Use host A."
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        crate::owner_requests::handle(
            crate::owner_requests::FORGET_REQUEST,
            &store,
            "owner",
            false,
            serde_json::json!({"sourceId": "f1", "text": "Use host A."}),
        )
        .expect("forget");
        let before = commits(&store);
        let reply = "{\"scope\":\"project\",\"text\":\"Use host A.\",\"date\":\"2026-11-03\"}\n{\"scope\":\"project\",\"text\":\"Use host A on Fridays\",\"date\":\"2026-11-03\"}\n";
        // When a facts batch proposes the line and a longer one containing it
        let outcome = extract(
            &store,
            &EngineConfig::default(),
            "session-o8-first",
            conversation(),
            &Fixed(reply.to_owned()),
            "settle",
            Duration::ZERO,
        )
        .await;
        // Then neither is committed and the batch is still consumed
        assert_eq!(outcome, FactsOutcome::NoFacts);
        assert_eq!(commits(&store), before);
        assert!(!store.paths.repo.join("notes/facts/2026-11.md").exists());
        assert!(
            read_consumed(&store)
                .consumed
                .contains_key("session-o8-first")
        );
        // When the owner teaches the line again from a new source
        crate::owner_requests::handle(
            crate::owner_requests::RECEIPTS_REQUEST,
            &store,
            "owner",
            false,
            serde_json::json!({"action": "teach", "sourceId": "t1", "text": "Use host A."}),
        )
        .expect("teach");
        let later = "{\"scope\":\"project\",\"text\":\"Use host A.\",\"date\":\"2026-11-04\"}\n";
        let outcome = extract(
            &store,
            &EngineConfig::default(),
            "session-o8-second",
            conversation(),
            &Fixed(later.to_owned()),
            "settle",
            Duration::ZERO,
        )
        .await;
        // Then a later facts record of it is allowed
        assert!(
            matches!(outcome, FactsOutcome::Committed { applied: 1, .. }),
            "{outcome:?}"
        );
    }

    /// Answers with no facts, after checking that the facts-runs lock is held during the call.
    struct HeldRunLock(std::path::PathBuf);

    impl TextModel for HeldRunLock {
        fn complete(&self, _system: String, _user: String) -> ModelFuture {
            let held = crate::engine::acquire_lock(&self.0, "probe", Duration::ZERO).is_err();
            Box::pin(async move {
                if held {
                    Ok(String::new())
                } else {
                    Err("the facts-runs lock was free during the model call".to_owned())
                }
            })
        }
    }

    #[tokio::test]
    async fn the_facts_runs_lock_is_held_across_the_model_call_and_released_after() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let lock = crate::locks::facts_runs_lock_path(&store.paths.locks);
        let outcome = extract(
            &store,
            &EngineConfig::default(),
            "s-lock",
            conversation(),
            &HeldRunLock(lock.clone()),
            "settle",
            Duration::ZERO,
        )
        .await;
        assert_eq!(outcome, FactsOutcome::NoFacts);
        assert!(crate::engine::acquire_lock(&lock, "probe", Duration::ZERO).is_ok());
    }

    #[tokio::test]
    async fn person_records_are_dropped_while_people_are_off() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let reply = "{\"scope\":\"person\",\"person\":{\"name\":\"Dana\",\"aliases\":[]},\"text\":\"Dana prefers tabs\",\"date\":\"2026-11-03\"}\n";
        let outcome = extract(
            &store,
            &EngineConfig::default(),
            "s3",
            conversation(),
            &Fixed(reply.to_owned()),
            "settle",
            Duration::ZERO,
        )
        .await;
        assert_eq!(outcome, FactsOutcome::NoFacts);
        assert!(!store.paths.repo.join("people").exists());
        assert_eq!(commits(&store), "1");
    }

    #[tokio::test]
    async fn person_records_create_a_card_when_people_are_on() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let view = serde_json::json!({"memory": {"people": {"enabled": true}}});
        let config = EngineConfig::for_identity(&view, &store.identity);
        let reply = "{\"scope\":\"person\",\"person\":{\"name\":\"Dana\",\"aliases\":[\"D\"]},\"text\":\"Dana prefers tabs\",\"date\":\"2026-11-03\"}\n";
        let outcome = extract(
            &store,
            &config,
            "s4",
            conversation(),
            &Fixed(reply.to_owned()),
            "settle",
            Duration::ZERO,
        )
        .await;
        assert!(
            matches!(outcome, FactsOutcome::Committed { applied: 1, .. }),
            "{outcome:?}"
        );
        let observations =
            std::fs::read_to_string(store.paths.repo.join("people/dana/observations.md"))
                .expect("observations");
        assert!(observations.contains("Dana prefers tabs"));
        assert!(store.paths.repo.join("people/dana/card.md").is_file());
    }
}
