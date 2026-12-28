//! Persisted task state: one `<id>.json` record per task in the state directory, next to the
//! child's final answer (`<id>.md`), its stderr log (`<id>.log`) and its session files
//! (`sessions/`).
use maho_support::process_probe::{ProcessProbe, probe};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The `failure_kind` of a task whose designated models all refused it (omo #11355).
pub const MODEL_CHAIN_EXHAUSTED: &str = "model_chain_exhausted";

/// Why a designated model refused a run (omo `ModelRefusalReason`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalReason {
    UsageLimit,
    NotSignedIn,
    ModelNotFound,
    /// The model's context window misses the start minimum (omo #11343).
    ModelContextTooSmall,
}

impl RefusalReason {
    /// The label shown for the reason.
    pub fn label(self) -> &'static str {
        match self {
            Self::UsageLimit => "usage limit",
            Self::NotSignedIn => "not signed in",
            Self::ModelNotFound => "model not found",
            Self::ModelContextTooSmall => "context window too small",
        }
    }
}

/// One designated model that refused a run of the task.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRefusal {
    /// `provider/id`.
    pub model: String,
    pub reason: RefusalReason,
    /// The first line of the provider's answer (at most 200 characters).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    /// Waiting for a concurrency slot.
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
    /// The process that owned the run ended before the child reported back.
    Interrupted,
}

impl TaskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
        }
    }
    pub fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Running)
    }
}

/// Which delegation feature started a task, when it was not a plain `task` call. Status reporting
/// uses it to count each unit of work once (task-integration.md §1.3): workflow nodes are reported
/// with their run, team members and workpool workers as tasks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnerKind {
    Workflow,
    Workpool,
    Team,
}

/// A message waiting for the task's next run (`docs/cleanroom/specs/task-control.md` §1.2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingMessage {
    pub id: String,
    pub text: String,
    /// Milliseconds since the Unix epoch.
    pub created_at: u64,
}

/// `delivered_at_ms` of a settled foreground run until its tool call returns the result. Records
/// written before this value existed have none there, although their call did return the result.
pub(crate) const OWED_BY_CALL: u64 = 0;

/// One delegated task.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TaskRecord {
    pub id: String,
    pub agent: String,
    pub description: String,
    pub status: TaskStatus,
    pub model: Option<String>,
    pub thinking: Option<String>,
    pub model_source: String,
    /// Session id of the child, reused by every run of this task (resume).
    pub session_id: String,
    pub cwd: PathBuf,
    pub background: bool,
    pub pid: Option<u32>,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
    /// Number of runs (1 + resumes).
    pub runs: u32,
    pub started_at_ms: u64,
    pub finished_at_ms: Option<u64>,
    /// Files the last run changed (when change tracking was on).
    #[serde(default)]
    pub changed_files: Vec<String>,
    /// Text the post-run hooks appended to the last result.
    #[serde(default)]
    pub hook_notes: Vec<String>,
    /// Tool allowlist of the child (kept for resumes).
    #[serde(default)]
    pub tools: Option<Vec<String>>,
    /// Tools removed from the child (kept for resumes).
    #[serde(default)]
    pub exclude_tools: Vec<String>,
    /// Variables added to the child's environment (kept for resumes).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub env: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub isolated: bool,
    /// Team (or other grouping) the task belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// Show the run in a terminal pane (`None` = the pane observer's default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane: Option<bool>,
    /// No generic background-result delivery (the group reports instead).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub quiet: bool,
    /// The name the task was spawned with (its id may carry a `-2`, `-3` suffix).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Session that spawned the task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_session: Option<String>,
    /// Root session of the owner (the owner itself for a top-level session).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_session: Option<String>,
    /// Messages delivered by the next run (`task_send` while no live channel exists, and steers
    /// written to a running child, keyed by their gateway delivery id; task.md Delta D7).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_messages: Vec<PendingMessage>,
    /// Providers a first run was moved away from after a credential failure (task.md Delta D4).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dropped_providers: Vec<String>,
    /// Models a first run was moved away from after a refusal scoped to that one model (omo
    /// #11355): the route does not serve it, its context window is too small, or its usage ran out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dropped_models: Vec<String>,
    /// Each designated model that refused a first run of this task, in order (omo
    /// model-refusals.ts).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_refusals: Vec<ModelRefusal>,
    /// [`MODEL_CHAIN_EXHAUSTED`] when every designated model refused the task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_kind: Option<String>,
    /// When the current run's child process was started (ms; the pid ownership check of
    /// task.md Delta D8).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid_started_at_ms: Option<u64>,
    /// The start token of that process ([`maho_support::process_probe`]), which tells it from a
    /// later process with the same pid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid_start: Option<String>,
    /// The feature that started the task (`None` = a plain `task` call).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_kind: Option<OwnerKind>,
    /// Spend of the child over every run of this task, in USD (task-integration.md §2.2; the
    /// side panel reads this name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    /// Assistant messages of the current run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turns: Option<u32>,
    /// Tool calls of the current run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    /// What the running child does now (one line); cleared when the run settles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<String>,
    /// When the parent session durably recorded this run's result (ms). Absent on a settled
    /// background run means its result still has to be delivered (task-integration.md §5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_at_ms: Option<u64>,
    /// Very short label for tight spaces (`task_summary`, at most 60 characters;
    /// task-integration.md §9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_summary: Option<String>,
    /// Per-task override of `task.isolation.apply` for an isolated task (`apply` parameter).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolation_apply: Option<bool>,
    /// Per-task override of `task.isolation.merge` (`patch` or `branch`) for an isolated task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolation_merge: Option<String>,
}

/// The child process of a run, as its record keeps it.
#[derive(Clone, Debug)]
pub(crate) struct ChildProcess {
    pid: u32,
    started_at_ms: u64,
    start: Option<String>,
}

impl ChildProcess {
    /// The child that was started just now as `pid`.
    pub(crate) fn started_now(pid: u32) -> Self {
        let start = match probe(pid) {
            ProcessProbe::Alive { start, .. } => start,
            ProcessProbe::Dead | ProcessProbe::Unknown => None,
        };
        Self {
            pid,
            started_at_ms: now_ms(),
            start,
        }
    }
}

impl TaskRecord {
    /// Records the process of the current run (`None` = not started).
    pub(crate) fn set_child(&mut self, child: Option<&ChildProcess>) {
        self.pid = child.map(|child| child.pid);
        self.pid_started_at_ms = child.map(|child| child.started_at_ms);
        self.pid_start = child.and_then(|child| child.start.clone());
    }

    /// Forgets the per-run counters before another run of the same task (the spend is kept: it
    /// covers every run).
    pub fn reset_run_usage(&mut self) {
        self.turns = None;
        self.tool_calls = None;
        self.input_tokens = None;
        self.output_tokens = None;
        self.cache_read_tokens = None;
        self.activity = None;
    }

    /// A settled background run whose result the parent has not recorded yet.
    pub fn awaits_delivery(&self) -> bool {
        !self.status.is_active() && self.background && !self.quiet && self.delivered_at_ms.is_none()
    }

    /// The label shown where space is tight: `task_summary`, else the name, else the
    /// description, else the id (task-integration.md §9).
    pub fn display_label(&self) -> &str {
        [
            self.task_summary.as_deref(),
            self.name.as_deref(),
            Some(self.description.as_str()),
        ]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|label| !label.is_empty())
        .unwrap_or(self.id.as_str())
    }
}

/// Milliseconds since the Unix epoch.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// File layout of one state directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StateDir {
    pub root: PathBuf,
}

impl StateDir {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
    pub fn record_path(&self, id: &str) -> PathBuf {
        self.root.join(format!("{id}.json"))
    }
    pub fn output_path(&self, id: &str) -> PathBuf {
        self.root.join(format!("{id}.md"))
    }
    pub fn log_path(&self, id: &str) -> PathBuf {
        self.root.join(format!("{id}.log"))
    }
    pub fn prompt_path(&self, id: &str) -> PathBuf {
        self.root.join(format!("{id}.prompt.md"))
    }
    /// The user message of the last run, which the child reads as its stdin.
    pub fn input_path(&self, id: &str) -> PathBuf {
        self.root.join(format!("{id}.input.md"))
    }
    pub fn sessions_dir(&self) -> PathBuf {
        self.root.join("sessions")
    }

    /// Writes `record` atomically (temp file + rename).
    ///
    /// # Errors
    /// Filesystem errors.
    pub fn save(&self, record: &TaskRecord) -> std::io::Result<()> {
        self.save_with(record, std::thread::sleep)
    }

    /// [`StateDir::save`] with the wait between its attempts (tests).
    fn save_with(&self, record: &TaskRecord, sleep: impl FnMut(Duration)) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.root)?;
        let path = self.record_path(&record.id);
        // One name per write: two processes can save the same task at once.
        let temp = maho_support::atomic::unique_temp_path(&path);
        let saved = std::fs::write(&temp, serde_json::to_vec_pretty(record)?)
            .and_then(|()| retry_shared(|| std::fs::rename(&temp, &path), sleep));
        if saved.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        saved
    }

    pub fn load(&self, id: &str) -> Option<TaskRecord> {
        self.load_with(id, std::thread::sleep)
    }

    /// [`StateDir::load`] with the wait between its attempts (tests).
    fn load_with(&self, id: &str, sleep: impl FnMut(Duration)) -> Option<TaskRecord> {
        let path = self.record_path(id);
        let mut bytes = Vec::new();
        retry_shared(
            || {
                bytes = std::fs::read(&path)?;
                Ok(())
            },
            sleep,
        )
        .ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Every record, oldest first.
    pub fn load_all(&self) -> Vec<TaskRecord> {
        let Ok(entries) = std::fs::read_dir(&self.root) else {
            return Vec::new();
        };
        let mut records: Vec<TaskRecord> = entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                let id = name.strip_suffix(".json")?;
                self.load(id)
            })
            .collect();
        records.sort_by(|a, b| a.started_at_ms.cmp(&b.started_at_ms).then(a.id.cmp(&b.id)));
        records
    }

    /// The last run's final answer.
    pub fn read_output(&self, id: &str) -> String {
        std::fs::read_to_string(self.output_path(id)).unwrap_or_default()
    }

    /// The tail of the last run's stderr log (at most `max` bytes, on a char boundary).
    pub fn read_log_tail(&self, id: &str, max: usize) -> String {
        let text = std::fs::read_to_string(self.log_path(id)).unwrap_or_default();
        if text.len() <= max {
            return text;
        }
        let mut start = text.len() - max;
        while !text.is_char_boundary(start) {
            start += 1;
        }
        text[start..].to_owned()
    }
}

/// Runs a record access again while Windows refuses it because another program (an antivirus, a
/// second mhc) holds the file: the bounded retries of [`maho_support::rename_over`], which a read
/// needs too.
fn retry_shared(
    access: impl FnMut() -> std::io::Result<()>,
    sleep: impl FnMut(Duration),
) -> std::io::Result<()> {
    maho_support::rename_over_with(cfg!(windows), access, sleep)
}

/// Whether process `pid` is alive. A process the system does not tell about counts as alive.
pub fn pid_alive(pid: u32) -> bool {
    probe(pid) != ProcessProbe::Dead
}

/// Slack for comparing a process's start time with the recorded spawn time (clock-tick and
/// boot-time rounding).
const START_SLACK_MS: u64 = 2_000;

/// What the operating system reports about a live process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessInfo {
    /// Command line, arguments joined with single spaces.
    pub command_line: String,
    /// Start time in ms since the Unix epoch, when known.
    pub started_at_ms: Option<u64>,
    /// Executable image path or name, when known.
    pub image: Option<String>,
}

/// Information about live process `pid`; `None` when it is gone or cannot be inspected.
#[cfg(target_os = "linux")]
pub fn process_info(pid: u32) -> Option<ProcessInfo> {
    let base = PathBuf::from(format!("/proc/{pid}"));
    let raw = std::fs::read(base.join("cmdline")).ok()?;
    let command_line = raw
        .split(|byte| *byte == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect::<Vec<_>>()
        .join(" ");
    let started_at_ms = linux_start_ms(&base);
    let image = std::fs::read_link(base.join("exe"))
        .ok()
        .map(|path| path.to_string_lossy().into_owned());
    Some(ProcessInfo {
        command_line,
        started_at_ms,
        image,
    })
}

/// Start time from `/proc/<pid>/stat` field 22 (clock ticks after boot) and `/proc/stat` `btime`.
#[cfg(target_os = "linux")]
fn linux_start_ms(base: &Path) -> Option<u64> {
    let stat = std::fs::read_to_string(base.join("stat")).ok()?;
    // Fields after the parenthesised command name; field 22 is the 20th of those.
    let after = &stat[stat.rfind(')')? + 1..];
    let ticks: u64 = after.split_whitespace().nth(19)?.parse().ok()?;
    let boot = std::fs::read_to_string("/proc/stat").ok()?;
    let btime: u64 = boot
        .lines()
        .find_map(|line| line.strip_prefix("btime "))?
        .trim()
        .parse()
        .ok()?;
    // USER_HZ is 100 on every Linux ABI mhc supports.
    Some(btime * 1_000 + ticks * 10)
}

/// Other Unix systems: `ps` (elapsed time and command line).
#[cfg(all(unix, not(target_os = "linux")))]
pub fn process_info(pid: u32) -> Option<ProcessInfo> {
    let output = std::process::Command::new("ps")
        .args([
            "-ww",
            "-p",
            &pid.to_string(),
            "-o",
            "etime=",
            "-o",
            "command=",
        ])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text.lines().next()?.trim();
    let (elapsed, command) = line.split_once(char::is_whitespace)?;
    let started_at_ms = parse_etime(elapsed).map(|secs| now_ms().saturating_sub(secs * 1_000));
    Some(ProcessInfo {
        command_line: command.trim().to_owned(),
        started_at_ms,
        image: None,
    })
}

/// `[[dd-]hh:]mm:ss` in seconds.
#[cfg(all(unix, not(target_os = "linux")))]
fn parse_etime(text: &str) -> Option<u64> {
    let (days, rest) = match text.split_once('-') {
        Some((days, rest)) => (days.parse::<u64>().ok()?, rest),
        None => (0, text),
    };
    let mut seconds = 0;
    for part in rest.split(':') {
        seconds = seconds * 60 + part.parse::<u64>().ok()?;
    }
    Some(days * 86_400 + seconds)
}

/// Windows: the process's image path and command line through PowerShell/CIM.
#[cfg(windows)]
pub fn process_info(pid: u32) -> Option<ProcessInfo> {
    let script = format!(
        "$p = Get-CimInstance Win32_Process -Filter 'ProcessId={pid}'; if ($p) {{ $p.ExecutablePath; $p.CommandLine }}"
    );
    let output = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let mut lines = text.lines();
    let image = lines.next()?.trim().to_owned();
    let command_line = lines.collect::<Vec<_>>().join(" ").trim().to_owned();
    (!image.is_empty()).then_some(ProcessInfo {
        command_line,
        started_at_ms: None,
        image: Some(image),
    })
}

#[cfg(not(any(unix, windows)))]
pub fn process_info(_pid: u32) -> Option<ProcessInfo> {
    None
}

/// Whether `info` describes the child of `record` (task.md Delta D8): its command line carries
/// `--session-id <session id>`; on Unix it did not start after the recorded spawn; on Windows
/// its image is the current executable.
pub fn matches_task_child(record: &TaskRecord, info: &ProcessInfo) -> bool {
    let session = record.session_id.trim();
    let tokens: Vec<&str> = info.command_line.split_whitespace().collect();
    let carries_session = !session.is_empty()
        && tokens
            .windows(2)
            .any(|pair| pair[0] == "--session-id" && pair[1] == session);
    if !carries_session {
        return false;
    }
    if cfg!(unix)
        && let (Some(started), Some(spawned)) = (info.started_at_ms, record.pid_started_at_ms)
        && started > spawned.saturating_add(START_SLACK_MS)
    {
        return false;
    }
    if cfg!(windows) {
        let own = std::env::current_exe().ok().and_then(|exe| {
            exe.file_name()
                .map(|name| name.to_string_lossy().to_lowercase())
        });
        let image = info.image.as_deref().map(|image| {
            Path::new(image)
                .file_name()
                .map(|name| name.to_string_lossy().to_lowercase())
                .unwrap_or_default()
        });
        if own.is_none() || image != own {
            return false;
        }
    }
    true
}

/// Whether the recorded process of `record` still runs, told by its start token. `None` when a
/// process may have the pid and no token tells whether it is the recorded one.
fn recorded_process_runs(record: &TaskRecord) -> Option<bool> {
    let Some(pid) = record.pid else {
        return Some(false);
    };
    match probe(pid) {
        ProcessProbe::Dead => Some(false),
        ProcessProbe::Unknown => None,
        ProcessProbe::Alive { start, .. } => Some(*record.pid_start.as_ref()? == start?),
    }
}

/// Whether the recorded pid of `record` is still alive **and** still that task's child.
pub fn is_task_child(record: &TaskRecord) -> bool {
    recorded_process_runs(record) != Some(false)
        && record
            .pid
            .and_then(process_info)
            .is_some_and(|info| matches_task_child(record, &info))
}

/// Whether the child of a running `record` may still run. Only a process that is certainly gone or
/// certainly another one says no: the answer is saved, and a run that goes on would be lost.
fn child_may_run(record: &TaskRecord) -> bool {
    recorded_process_runs(record).unwrap_or_else(|| {
        // A record without a token (an older mhc wrote it) is told by its command line.
        record
            .pid
            .and_then(process_info)
            .is_none_or(|info| matches_task_child(record, &info))
    })
}

/// Marks a record `interrupted` when it is active but no live process owns it (its owner process
/// ended). Returns whether the record changed.
pub fn reconcile(record: &mut TaskRecord, owned_here: bool) -> bool {
    if !record.status.is_active() || owned_here {
        return false;
    }
    if record.status == TaskStatus::Running && child_may_run(record) {
        return false;
    }
    record.status = TaskStatus::Interrupted;
    record.finished_at_ms.get_or_insert_with(now_ms);
    true
}

/// The default state directory of a parent session: `<agent dir>/tasks/<session id>`.
pub fn default_state_root(agent_dir: &Path, session_id: &str) -> PathBuf {
    let session: String = session_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let session = if session.is_empty() {
        "default".to_owned()
    } else {
        session
    };
    agent_dir.join("tasks").join(session)
}

/// `task.ttl_ms` (task-integration.md §16): removes the records of `state` that settled more than
/// `ttl_ms` before `now_ms` and have nothing left to deliver, by message or by their tool call,
/// with their output, log, prompt, input and session files. Active and undelivered records stay. Returns
/// the removed ids.
pub fn sweep_expired(state: &StateDir, ttl_ms: u64, now_ms: u64) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(&state.root) else {
        return Vec::new();
    };
    let mut removed = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(id) = name.strip_suffix(".json") else {
            continue;
        };
        let Ok(bytes) = std::fs::read(entry.path()) else {
            continue;
        };
        let Ok(record) = serde_json::from_slice::<TaskRecord>(&bytes) else {
            continue;
        };
        let expired = record
            .finished_at_ms
            .is_some_and(|finished| now_ms.saturating_sub(finished) > ttl_ms);
        let undelivered = record.awaits_delivery() || record.delivered_at_ms == Some(OWED_BY_CALL);
        if record.status.is_active() || !expired || undelivered {
            continue;
        }
        for path in [
            state.output_path(id),
            state.log_path(id),
            state.prompt_path(id),
            state.input_path(id),
            state.record_path(id),
        ] {
            let _ = std::fs::remove_file(path);
        }
        let session = record.session_id.trim();
        if !session.is_empty()
            && let Ok(sessions) = std::fs::read_dir(state.sessions_dir())
        {
            for file in sessions.filter_map(Result::ok) {
                if file.file_name().to_string_lossy().contains(session) {
                    let _ = std::fs::remove_file(file.path());
                }
            }
        }
        removed.push(id.to_owned());
    }
    removed.sort();
    removed
}

#[cfg(test)]
pub(crate) fn sample(id: &str) -> TaskRecord {
    TaskRecord {
        id: id.to_owned(),
        agent: "task".into(),
        description: "do it".into(),
        status: TaskStatus::Running,
        model: None,
        thinking: None,
        model_source: "parent".into(),
        session_id: "s".into(),
        cwd: PathBuf::from("/"),
        background: false,
        pid: None,
        exit_code: None,
        error: None,
        runs: 1,
        started_at_ms: 1,
        finished_at_ms: None,
        changed_files: Vec::new(),
        hook_notes: Vec::new(),
        tools: None,
        exclude_tools: Vec::new(),
        env: std::collections::BTreeMap::new(),
        isolated: false,
        group: None,
        pane: None,
        quiet: false,
        name: None,
        owner_session: None,
        root_session: None,
        pending_messages: Vec::new(),
        dropped_providers: Vec::new(),
        dropped_models: Vec::new(),
        model_refusals: Vec::new(),
        failure_kind: None,
        pid_started_at_ms: None,
        pid_start: None,
        owner_kind: None,
        cost_usd: None,
        turns: None,
        tool_calls: None,
        input_tokens: None,
        output_tokens: None,
        cache_read_tokens: None,
        activity: None,
        delivered_at_ms: None,
        task_summary: None,
        isolation_apply: None,
        isolation_merge: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_load_and_reconcile() {
        let dir = tempfile::tempdir().expect("tmp");
        let state = StateDir::new(dir.path().join("s"));
        let mut record = sample("A");
        state.save(&record).expect("save");
        assert_eq!(state.load("A"), Some(record.clone()));
        assert_eq!(state.load_all().len(), 1);
        // A save that fails keeps the stored record and leaves no temp file.
        std::fs::create_dir(state.record_path("B")).expect("mkdir");
        state
            .save(&sample("B"))
            .expect_err("a directory is in the way");
        let names = std::fs::read_dir(dir.path().join("s")).expect("dir");
        assert_eq!(names.count(), 2);
        assert!(!reconcile(&mut record, true));
        assert!(reconcile(&mut record, false));
        assert_eq!(record.status, TaskStatus::Interrupted);
        assert!(!reconcile(&mut record, false));
    }

    /// A second session lists a task whose child runs: only a child that is gone, or a later
    /// process with its pid, interrupts the record.
    #[test]
    fn a_running_record_with_a_live_child_stays_running() {
        let mut record = sample("A");
        record.set_child(Some(&ChildProcess::started_now(std::process::id())));
        assert!(record.pid_start.is_some(), "{record:?}");
        assert!(!reconcile(&mut record, false));
        assert_eq!(record.status, TaskStatus::Running);

        let mut reused = record.clone();
        reused.pid_start = Some("another start".into());
        assert!(reconcile(&mut reused, false));
        assert_eq!(reused.status, TaskStatus::Interrupted);
        assert!(!is_task_child(&reused));

        // Without a token this program is no child of the task: its command line names no session.
        let mut without_token = record.clone();
        without_token.pid_start = None;
        assert!(reconcile(&mut without_token, false));

        let mut child = std::process::Command::new(std::env::current_exe().expect("exe"))
            .arg("--list")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("child");
        record.set_child(Some(&ChildProcess::started_now(child.id())));
        child.wait().expect("wait");
        assert!(reconcile(&mut record, false));
    }

    /// Opens `path` as a scanner does that lets no one else replace (or, without
    /// `share_read`, read) the file.
    #[cfg(windows)]
    fn hold(path: &Path, share_read: bool) -> std::fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(if share_read { FILE_SHARE_READ } else { 0 })
            .open(path)
            .expect("hold")
    }

    /// The holder lets go after the first refused attempt.
    #[cfg(windows)]
    #[test]
    fn a_record_another_program_holds_is_saved_and_loaded() {
        let dir = tempfile::tempdir().expect("tmp");
        let state = StateDir::new(dir.path());
        let mut record = sample("A");
        state.save(&record).expect("save");

        record.runs = 2;
        let mut held = Some(hold(&state.record_path("A"), true));
        state
            .save_with(&record, |_| drop(held.take()))
            .expect("saved after the release");
        assert!(held.is_none(), "the first attempt was refused");

        let mut held = Some(hold(&state.record_path("A"), false));
        let loaded = state.load_with("A", |_| drop(held.take()));
        assert!(held.is_none(), "the first attempt was refused");
        assert_eq!(loaded, Some(record));
    }

    /// task.md Delta D8: the command-line and start-time checks.
    #[test]
    fn task_child_match() {
        let mut record = sample("A");
        record.session_id = "sid-1".into();
        record.pid_started_at_ms = Some(10_000);
        let info = |command: &str, started: Option<u64>| ProcessInfo {
            command_line: command.to_owned(),
            started_at_ms: started,
            image: None,
        };
        if cfg!(unix) {
            assert!(matches_task_child(
                &record,
                &info("mhc -p --session-id sid-1 --name A", Some(9_000))
            ));
            assert!(!matches_task_child(&record, &info("sleep 30", Some(9_000))));
            assert!(!matches_task_child(
                &record,
                &info("mhc --session-id sid-10", Some(9_000))
            ));
            // A process started well after the spawn reuses the pid.
            assert!(!matches_task_child(
                &record,
                &info("mhc -p --session-id sid-1", Some(60_000))
            ));
            record.pid_started_at_ms = None;
            assert!(matches_task_child(
                &record,
                &info("mhc -p --session-id sid-1", Some(60_000))
            ));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn own_process_info() {
        let info = process_info(std::process::id()).expect("info");
        assert!(!info.command_line.is_empty());
        let started = info.started_at_ms.expect("start");
        assert!(started <= now_ms() + START_SLACK_MS, "{started}");
    }

    #[test]
    fn log_tail_respects_char_boundaries() {
        let dir = tempfile::tempdir().expect("tmp");
        let state = StateDir::new(dir.path());
        std::fs::write(state.log_path("A"), "ab\u{e9}cd").expect("write");
        assert_eq!(state.read_log_tail("A", 3), "cd");
        assert_eq!(state.read_log_tail("A", 100), "ab\u{e9}cd");
    }

    #[test]
    fn default_root_sanitizes_session() {
        assert_eq!(
            default_state_root(Path::new("/a"), "x/y"),
            PathBuf::from("/a/tasks/x_y")
        );
    }

    /// task-integration.md §16 test 3: expired delivered records go, undelivered ones stay.
    #[test]
    fn ttl_sweep_keeps_active_and_undelivered_records() {
        let dir = tempfile::tempdir().expect("tmp");
        let state = StateDir::new(dir.path());
        let now = 10_000;
        let mut done = sample("Done");
        done.status = TaskStatus::Completed;
        done.background = true;
        done.finished_at_ms = Some(now - 2_000);
        done.session_id = "done-session".into();
        state.save(&done).expect("save");
        std::fs::write(state.output_path("Done"), "out").expect("out");
        std::fs::write(state.input_path("Done"), "in").expect("in");
        std::fs::create_dir_all(state.sessions_dir()).expect("sessions");
        let session_file = state.sessions_dir().join("2026_done-session.jsonl");
        std::fs::write(&session_file, "{}").expect("session");
        done.delivered_at_ms = Some(now - 1_500);
        state.save(&done).expect("save");
        let mut waiting = done.clone();
        waiting.id = "Waiting".into();
        waiting.session_id = "waiting-session".into();
        waiting.delivered_at_ms = None;
        state.save(&waiting).expect("save");
        let mut owed = done.clone();
        owed.id = "Owed".into();
        owed.session_id = "owed-session".into();
        owed.background = false;
        owed.delivered_at_ms = Some(OWED_BY_CALL);
        state.save(&owed).expect("save");
        let mut recent = done.clone();
        recent.id = "Recent".into();
        recent.background = false;
        recent.finished_at_ms = Some(now - 500);
        state.save(&recent).expect("save");
        let mut running = sample("Running");
        running.finished_at_ms = None;
        state.save(&running).expect("save");
        assert_eq!(sweep_expired(&state, 1_000, now), ["Done"]);
        assert!(!state.record_path("Done").exists());
        assert!(!state.output_path("Done").exists());
        assert!(!state.input_path("Done").exists());
        assert!(!session_file.exists());
        for kept in ["Waiting", "Owed", "Recent", "Running"] {
            assert!(state.record_path(kept).exists(), "{kept}");
        }
    }

    #[test]
    fn display_label_prefers_the_summary() {
        let mut record = sample("Id");
        assert_eq!(record.display_label(), "do it");
        record.name = Some("Named".into());
        assert_eq!(record.display_label(), "Named");
        record.task_summary = Some("short".into());
        assert_eq!(record.display_label(), "short");
        record.task_summary = None;
        record.name = None;
        record.description = " ".into();
        assert_eq!(record.display_label(), "Id");
    }
}
