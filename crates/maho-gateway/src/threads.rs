//! The `thread_*` tools (`docs/cleanroom/specs/tool-integrations.md` §9): peer control of the
//! sessions on this machine through the gateway store, session lifecycle (create, handoff) and the
//! chat relay ([`crate::relay`]). Each tool is a plain async function over a [`ThreadEnv`].

use crate::control::{ControlAction, ControlRecord, ControlReply, ReasoningScope};
use crate::relay;
use crate::store::{Delivery, Endpoint, Mode, Sender, Store, open_locked, valid_id, write_atomic};
use crate::tools::ToolOutcome;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// The tool names (interface facts).
pub const THREAD_TOOL_NAMES: [&str; 17] = [
    "thread_create",
    "thread_list",
    "thread_read",
    "thread_send",
    "thread_interrupt",
    "thread_close",
    "thread_handoff",
    "thread_rename",
    "thread_set_model",
    "thread_set_reasoning",
    "thread_archive",
    "thread_report",
    "thread_outbox",
    "thread_outbox_ack",
    "thread_answer",
    "thread_bind",
    "thread_bindings",
];

pub const MAX_MESSAGE_BYTES: usize = 32_768;
pub const MAX_SUMMARY_CHARS: usize = 200;
pub const MAX_NAME_CHARS: usize = 200;
pub const MAX_ALIAS_CHARS: usize = 64;
pub const DEFAULT_READ_BYTES: u64 = 131_072;
pub const MAX_READ_BYTES: u64 = 1_048_576;
pub const MAX_WAIT_MS: u64 = 600_000;
/// How long a repeated `idempotency_key` returns the first result.
pub const IDEMPOTENCY_WINDOW_MS: i64 = 10 * 60 * 1000;
/// How long a result that depends on the target waits for its reply.
pub const REPLY_WAIT: Duration = Duration::from_secs(5);
/// How long `thread_create`/`thread_handoff` wait for a launched session to register.
pub const BOOT_WAIT: Duration = Duration::from_secs(60);
/// The reasoning levels `thread_set_reasoning` accepts.
pub const REASONING_LEVELS: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];
/// Environment variable carrying a boot token to a launched session.
pub const BOOT_ENV: &str = "MAHO_GATEWAY_BOOT";

const POLL: Duration = Duration::from_millis(50);
const LATEST_OUTPUT_SCAN_BYTES: u64 = 256 * 1024;

/// The status of a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadStatus {
    Running,
    Idle,
    Inactive,
    Archived,
}

impl ThreadStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Idle => "idle",
            Self::Inactive => "inactive",
            Self::Archived => "archived",
        }
    }
}

/// The session calling a tool.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ThreadCaller {
    pub session_id: String,
    pub name: Option<String>,
    pub cwd: PathBuf,
    /// Hop of the delivery this session last received (0 after user input).
    pub hop: u32,
    /// Whether this session may start other sessions (not from print-mode children).
    pub can_launch: bool,
    /// The permission mode every session this one starts inherits.
    pub permissions: LaunchPermissions,
}

/// The permission mode a started session inherits from the session that started it: that
/// session's `--permission-preset` and `--permission` values (`None` = not set there) and its
/// `--exclude-tools` entries, read when the tool runs. A started session never runs with less
/// restriction than the session that started it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LaunchPermissions {
    pub preset: Option<String>,
    pub rules: Option<String>,
    pub exclude_tools: Vec<String>,
}

impl LaunchPermissions {
    /// The mhc arguments that apply this mode; none when nothing is set.
    pub fn args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if !self.exclude_tools.is_empty() {
            args.push("--exclude-tools".to_owned());
            args.push(self.exclude_tools.join(","));
        }
        if let Some(preset) = &self.preset {
            args.push("--permission-preset".to_owned());
            args.push(preset.clone());
        }
        if let Some(rules) = &self.rules {
            args.push("--permission".to_owned());
            args.push(rules.clone());
        }
        args
    }
}

/// What a launcher starts: a long-lived mhc session in `cwd` that reads its boot token from
/// [`BOOT_ENV`] and uses the store at `store_root`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchSpec {
    pub cwd: PathBuf,
    pub boot: String,
    pub store_root: PathBuf,
    /// Reopen this session file instead of starting a new session.
    pub session_file: Option<PathBuf>,
    /// The calling session's permission mode, passed on to the started session.
    pub permissions: LaunchPermissions,
}

/// Stops a launched session again.
pub type AbortLaunch = Box<dyn FnOnce() -> Result<(), String> + Send>;

/// A session process started by a [`SessionLauncher`].
pub struct Launched {
    /// The multiplexer pane id when it opened in one.
    pub pane: Option<String>,
    /// Ends the process (or closes its pane); called when the session does not register within
    /// the boot wait, so a failed start leaves nothing running.
    pub abort: AbortLaunch,
}

/// Starts session processes for `thread_create` and `thread_handoff`.
pub trait SessionLauncher: Send + Sync + std::fmt::Debug {
    /// Starts the session.
    ///
    /// # Errors
    /// The process could not be started.
    fn launch(&self, spec: &LaunchSpec) -> Result<Launched, String>;
}

/// Called after a control record was queued (target session id, record).
pub type ControlNotify = Arc<dyn Fn(&str, &ControlRecord) + Send + Sync>;

/// Everything a thread tool needs.
#[derive(Clone)]
pub struct ThreadEnv {
    pub store: Store,
    pub caller: ThreadCaller,
    pub max_hops: u32,
    pub reply_wait: Duration,
    pub boot_wait: Duration,
    pub launcher: Option<Arc<dyn SessionLauncher>>,
    pub on_control: Option<ControlNotify>,
}

impl ThreadEnv {
    pub fn new(store: Store, caller: ThreadCaller, max_hops: u32) -> Self {
        Self {
            store,
            caller,
            max_hops,
            reply_wait: REPLY_WAIT,
            boot_wait: BOOT_WAIT,
            launcher: None,
            on_control: None,
        }
    }
}

/// A tool error with its `details.code`.
pub fn fail(code: &str, text: impl Into<String>, extra: Value) -> ToolOutcome {
    let text = text.into();
    let mut details = json!({"code": code, "error": text});
    if let (Value::Object(details), Value::Object(extra)) = (&mut details, extra) {
        details.extend(extra);
    }
    ToolOutcome {
        text,
        details,
        is_error: true,
    }
}

pub(crate) fn invalid(text: impl Into<String>) -> ToolOutcome {
    fail("invalid_arguments", text, Value::Null)
}

fn io(text: impl Into<String>) -> ToolOutcome {
    fail("io", text, Value::Null)
}

/// A successful result whose text is its details as JSON.
pub fn success(details: Value) -> ToolOutcome {
    ToolOutcome {
        text: serde_json::to_string_pretty(&details).unwrap_or_default(),
        details,
        is_error: false,
    }
}

pub(crate) type Outcome<T> = Result<T, ToolOutcome>;

pub(crate) fn text_param<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn bool_param(params: &Value, key: &str) -> Outcome<Option<bool>> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(invalid(format!("`{key}` must be a boolean"))),
    }
}

pub(crate) fn u64_param(params: &Value, key: &str, min: u64, max: u64) -> Outcome<Option<u64>> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => match value.as_u64() {
            Some(number) if (min..=max).contains(&number) => Ok(Some(number)),
            _ => Err(invalid(format!(
                "`{key}` must be an integer between {min} and {max}"
            ))),
        },
    }
}

fn bounded_text<'a>(params: &'a Value, key: &str, max_chars: usize) -> Outcome<Option<&'a str>> {
    match text_param(params, key) {
        Some(text) if text.chars().count() > max_chars => Err(invalid(format!(
            "`{key}` is longer than {max_chars} characters"
        ))),
        other => Ok(other),
    }
}

pub(crate) fn message_param<'a>(params: &'a Value, key: &str) -> Outcome<&'a str> {
    let message = params
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| invalid(format!("`{key}` is required")))?;
    if message.len() > MAX_MESSAGE_BYTES {
        return Err(invalid(format!(
            "`{key}` is longer than {MAX_MESSAGE_BYTES} bytes"
        )));
    }
    Ok(message)
}

/// Whether `alias` is 1-64 characters of `[A-Za-z0-9_.-]`.
pub fn valid_alias(alias: &str) -> bool {
    !alias.is_empty()
        && alias.chars().count() <= MAX_ALIAS_CHARS
        && alias
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

fn alias_param(params: &Value) -> Outcome<Option<&str>> {
    match params.get("alias").and_then(Value::as_str) {
        None => Ok(None),
        Some(alias) if valid_alias(alias) => Ok(Some(alias)),
        Some(alias) => Err(invalid(format!(
            "alias {alias:?} must be 1-{MAX_ALIAS_CHARS} characters of letters, digits, `_`, `.` and `-`"
        ))),
    }
}

/// The workspace of `cwd`: the nearest ancestor holding `.git`, else `cwd` itself.
pub fn workspace_of(cwd: &Path) -> PathBuf {
    cwd.ancestors()
        .find(|dir| dir.join(".git").exists())
        .unwrap_or(cwd)
        .to_path_buf()
}

/// A session as the thread tools see it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadRow {
    pub endpoint: Endpoint,
    pub status: ThreadStatus,
    pub live: bool,
}

impl ThreadRow {
    fn id(&self) -> &str {
        &self.endpoint.session_id
    }
}

/// Every session the store knows: live ones, then exited ones (`inactive`), with the archive
/// marker applied.
pub fn all_rows(store: &Store) -> Vec<ThreadRow> {
    let mut rows: Vec<ThreadRow> = store
        .live()
        .into_iter()
        .map(|endpoint| {
            let running = endpoint.turn.as_ref().is_some_and(|turn| turn.running);
            ThreadRow {
                endpoint,
                status: if running {
                    ThreadStatus::Running
                } else {
                    ThreadStatus::Idle
                },
                live: true,
            }
        })
        .collect();
    let mut known = store.known();
    known.sort_by(|a, b| a.started_at.cmp(&b.started_at));
    for endpoint in known {
        if rows.iter().all(|row| row.id() != endpoint.session_id) {
            rows.push(ThreadRow {
                endpoint,
                status: ThreadStatus::Inactive,
                live: false,
            });
        }
    }
    for row in &mut rows {
        if store.is_archived(&row.endpoint.session_id) {
            row.status = ThreadStatus::Archived;
        }
    }
    rows
}

fn scoped_rows(env: &ThreadEnv, all_scope: bool) -> Vec<ThreadRow> {
    let rows = all_rows(&env.store);
    if all_scope {
        return rows;
    }
    let home = workspace_of(&env.caller.cwd);
    let mut cache: HashMap<String, PathBuf> = HashMap::new();
    rows.into_iter()
        .filter(|row| {
            row.endpoint.session_id == env.caller.session_id
                || *cache
                    .entry(row.endpoint.cwd.clone())
                    .or_insert_with(|| workspace_of(Path::new(&row.endpoint.cwd)))
                    == home
        })
        .collect()
}

fn candidate(row: &ThreadRow) -> Value {
    json!({"thread": row.endpoint.session_id, "name": row.endpoint.name, "cwd": row.endpoint.cwd})
}

/// How a target may be matched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Lookup {
    all_scope: bool,
    fuzzy: bool,
    allow_self: bool,
}

fn resolve(env: &ThreadEnv, target: &str, lookup: Lookup) -> Outcome<ThreadRow> {
    let target = target.trim();
    let rows = scoped_rows(env, lookup.all_scope);
    let caller = env.caller.session_id.as_str();
    let finish = |row: ThreadRow| -> Outcome<ThreadRow> {
        if !lookup.allow_self && row.id() == caller {
            Err(fail(
                "self_target",
                "a session cannot target itself with this tool",
                Value::Null,
            ))
        } else {
            Ok(row)
        }
    };
    if target == "self" {
        return match rows.into_iter().find(|row| row.id() == caller) {
            Some(row) => finish(row),
            None => Err(fail(
                "not_found",
                "this session is not registered with the gateway",
                Value::Null,
            )),
        };
    }
    let lower = target.to_lowercase();
    let stages: [&dyn Fn(&ThreadRow) -> bool; 5] = [
        &|row| row.id() == target,
        &|row| row.endpoint.alias.as_deref() == Some(target),
        &|row| {
            row.endpoint
                .name
                .as_deref()
                .is_some_and(|name| name.to_lowercase() == lower)
        },
        &|row| target.chars().count() >= 4 && row.id().starts_with(target),
        &|row| {
            lookup.fuzzy
                && row
                    .endpoint
                    .name
                    .as_deref()
                    .is_some_and(|name| name.to_lowercase().contains(&lower))
        },
    ];
    if !target.is_empty() {
        for stage in stages {
            let matches: Vec<&ThreadRow> = rows.iter().filter(|row| stage(row)).collect();
            match matches.as_slice() {
                [] => {}
                [one] => return finish((*one).clone()),
                many => {
                    return Err(fail(
                        "ambiguous",
                        format!("\"{target}\" matches several sessions"),
                        json!({"candidates": many.iter().map(|row| candidate(row)).collect::<Vec<_>>()}),
                    ));
                }
            }
        }
    }
    Err(fail(
        "not_found",
        format!("no session matches \"{target}\""),
        Value::Null,
    ))
}

fn self_or(params: &Value) -> &str {
    text_param(params, "thread").unwrap_or("self")
}

fn lookup(params: &Value, allow_self: bool) -> Outcome<Lookup> {
    Ok(Lookup {
        all_scope: bool_param(params, "all_scope")?.unwrap_or(false),
        fuzzy: false,
        allow_self,
    })
}

fn require_live(row: &ThreadRow) -> Outcome<()> {
    if row.live {
        Ok(())
    } else {
        Err(fail(
            "not_live",
            format!(
                "session {} is not running; only thread_read, thread_rename and thread_archive work on it",
                row.id()
            ),
            json!({"thread": row.id()}),
        ))
    }
}

async fn wait_for<T>(limit: Duration, mut probe: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        if let Some(found) = probe() {
            return Some(found);
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return None;
        }
        tokio::time::sleep(POLL.min(deadline - now)).await;
    }
}

async fn control(
    env: &ThreadEnv,
    target: &str,
    action: ControlAction,
    limit: Duration,
) -> Outcome<Option<ControlReply>> {
    let record = ControlRecord::new(&env.caller.session_id, action);
    env.store
        .send_control(target, &record)
        .map_err(|error| io(format!("cannot queue the request: {error}")))?;
    if let Some(notify) = &env.on_control {
        notify(target, &record);
    }
    Ok(wait_for(limit, || env.store.take_reply(&record.id)).await)
}

// ---- idempotency ledger ----------------------------------------------------------------------

fn fnv1a(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

fn ledger_path(env: &ThreadEnv, tool: &str, key: &str) -> Option<PathBuf> {
    valid_id(&env.caller.session_id).then(|| {
        env.store
            .root()
            .join("ledger")
            .join(&env.caller.session_id)
            .join(format!("{tool}-{:016x}.json", fnv1a(key)))
    })
}

/// What the ledger says about a call carrying an idempotency key.
enum LedgerClaim {
    /// This call owns the key and must record its outcome in the ledger file (if any).
    Run(Option<PathBuf>),
    /// A call with this key already succeeded inside the window.
    Replay(ToolOutcome),
    /// A call with this key is still running.
    Busy,
}

/// The record in `text` when it belongs to `key` and is still inside the window.
fn live_record(text: &str, key: &str) -> Option<Value> {
    let record: Value = serde_json::from_str(text).ok()?;
    let at = record.get("at_ms")?.as_i64()?;
    (chrono::Utc::now().timestamp_millis() - at <= IDEMPOTENCY_WINDOW_MS
        && record.get("key")?.as_str()? == key)
        .then_some(record)
}

fn replay(record: &Value) -> Option<ToolOutcome> {
    Some(ToolOutcome {
        text: record.get("text")?.as_str()?.to_owned(),
        details: record.get("details")?.clone(),
        is_error: false,
    })
}

fn rewrite(file: &mut std::fs::File, bytes: &[u8]) -> std::io::Result<()> {
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Removes ledger records not touched for longer than the window.
fn prune_ledger(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let window = Duration::from_millis(u64::try_from(IDEMPOTENCY_WINDOW_MS).unwrap_or(u64::MAX));
    for entry in entries.flatten() {
        let stale = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > window);
        if stale {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Decides, under the OS lock of the key's ledger file, whether this call runs: a fresh claim is
/// written before the lock is released, so a concurrent call with the same key (in this or
/// another process) sees it and does not act a second time.
fn ledger_claim(env: &ThreadEnv, tool: &str, key: &str) -> Outcome<LedgerClaim> {
    let Some(path) = ledger_path(env, tool, key) else {
        return Ok(LedgerClaim::Run(None));
    };
    if let Some(dir) = path.parent() {
        prune_ledger(dir);
    }
    let claim = || -> std::io::Result<LedgerClaim> {
        let mut file = open_locked(&path)?;
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        if let Some(record) = live_record(&text, key) {
            if record.get("pending").and_then(Value::as_bool) == Some(true) {
                return Ok(LedgerClaim::Busy);
            }
            if let Some(outcome) = replay(&record) {
                return Ok(LedgerClaim::Replay(outcome));
            }
        }
        let pending = json!({
            "key": key,
            "at_ms": chrono::Utc::now().timestamp_millis(),
            "pending": true,
        });
        rewrite(&mut file, pending.to_string().as_bytes())?;
        Ok(LedgerClaim::Run(Some(path.clone())))
    };
    claim().map_err(|error| io(format!("cannot use the idempotency ledger: {error}")))
}

/// Records the outcome of a claimed call: a success is replayed to later calls with the key, a
/// failure clears the claim so the key can be retried.
fn ledger_finish(path: &Path, key: &str, outcome: &ToolOutcome) {
    let record = if outcome.is_error {
        String::new()
    } else {
        json!({
            "key": key,
            "at_ms": chrono::Utc::now().timestamp_millis(),
            "text": outcome.text,
            "details": outcome.details,
        })
        .to_string()
    };
    let written = open_locked(path).and_then(|mut file| rewrite(&mut file, record.as_bytes()));
    if let Err(error) = written {
        maho_ext_api::diagnostic(&format!(
            "gateway: cannot record the idempotency key outcome: {error}"
        ));
    }
}

/// Runs thread tool `tool` with `params`. A repeat with the same `idempotency_key` by the same
/// caller within ten minutes returns the first successful result without acting again.
pub async fn run(env: &ThreadEnv, tool: &str, params: &Value) -> ToolOutcome {
    let key = text_param(params, "idempotency_key").map(str::to_owned);
    let ledger = match &key {
        None => None,
        Some(key) => match ledger_claim(env, tool, key) {
            Ok(LedgerClaim::Run(path)) => path,
            Ok(LedgerClaim::Replay(previous)) => return previous,
            Ok(LedgerClaim::Busy) => {
                return fail(
                    "in_progress",
                    "a call with this idempotency_key is still running; retry after it finishes",
                    Value::Null,
                );
            }
            Err(error) => return error,
        },
    };
    let outcome = match tool {
        "thread_list" => list(env, params),
        "thread_read" => read(env, params).await,
        "thread_send" => send(env, params),
        "thread_interrupt" => interrupt(env, params).await,
        "thread_close" => close(env, params).await,
        "thread_rename" => rename(env, params).await,
        "thread_set_model" => set_model(env, params).await,
        "thread_set_reasoning" => set_reasoning(env, params).await,
        "thread_archive" => archive(env, params),
        "thread_create" => create(env, params).await,
        "thread_handoff" => handoff(env, params).await,
        "thread_bind" => relay::bind(env, params),
        "thread_bindings" => relay::bindings(env),
        "thread_report" => relay::report(env, params),
        "thread_outbox" => relay::outbox(env, params),
        "thread_outbox_ack" => relay::outbox_ack(env, params),
        "thread_answer" => relay::answer(env, params),
        other => Err(fail(
            "unsupported",
            format!("unknown thread tool {other}"),
            Value::Null,
        )),
    }
    .unwrap_or_else(|error| error);
    if let (Some(path), Some(key)) = (&ledger, &key) {
        ledger_finish(path, key, &outcome);
    }
    outcome
}

// ---- stage A ---------------------------------------------------------------------------------

fn row_json(env: &ThreadEnv, row: &ThreadRow) -> Value {
    json!({
        "thread": row.endpoint.session_id,
        "name": row.endpoint.name,
        "alias": row.endpoint.alias,
        "status": row.status.as_str(),
        "cwd": row.endpoint.cwd,
        "model": row.endpoint.model,
        "started_at": row.endpoint.started_at,
        "self": row.endpoint.session_id == env.caller.session_id,
    })
}

fn list(env: &ThreadEnv, params: &Value) -> Outcome<ToolOutcome> {
    let all_scope = bool_param(params, "all_scope")?.unwrap_or(false);
    let states: Option<Vec<ThreadStatus>> = match params.get("state") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) if !items.is_empty() => Some(
            items
                .iter()
                .map(|item| serde_json::from_value(item.clone()))
                .collect::<Result<_, _>>()
                .map_err(|_| {
                    invalid("`state` entries must be running, idle, inactive or archived")
                })?,
        ),
        Some(_) => return Err(invalid("`state` must be a non-empty array")),
    };
    let rows: Vec<Value> = scoped_rows(env, all_scope)
        .iter()
        .filter(|row| match &states {
            Some(states) => states.contains(&row.status),
            None => row.status != ThreadStatus::Archived,
        })
        .map(|row| row_json(env, row))
        .collect();
    Ok(success(json!({"threads": rows})))
}

/// One window of a session transcript.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TranscriptChunk {
    pub text: String,
    /// Byte offset to pass back as the next cursor.
    pub cursor: u64,
    pub truncated: bool,
    pub latest_output: Option<String>,
}

fn content_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn clip(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut clipped: String = text.chars().take(max_chars).collect();
    clipped.push('…');
    clipped
}

/// The rendered line of one session entry and, for assistant messages, their text.
fn render_entry(line: &str) -> Option<(String, Option<String>)> {
    let entry: Value = serde_json::from_str(line).ok()?;
    if entry.get("type").and_then(Value::as_str) != Some("message") {
        return None;
    }
    let message = entry.get("message")?;
    let content = message.get("content").unwrap_or(&Value::Null);
    match message.get("role").and_then(Value::as_str)? {
        "user" => {
            let text = content_text(content);
            (!text.trim().is_empty()).then(|| (format!("user: {text}"), None))
        }
        "assistant" => {
            let text = content_text(content);
            let mut lines = Vec::new();
            if !text.trim().is_empty() {
                lines.push(format!("assistant: {text}"));
            }
            for call in content
                .as_array()
                .into_iter()
                .flatten()
                .filter(|block| block.get("type").and_then(Value::as_str) == Some("toolCall"))
            {
                let name = call.get("name").and_then(Value::as_str).unwrap_or("?");
                let arguments = call
                    .get("arguments")
                    .map(Value::to_string)
                    .unwrap_or_default();
                lines.push(format!("tool call: {name} {}", clip(&arguments, 120)));
            }
            (!lines.is_empty())
                .then(|| (lines.join("\n"), (!text.trim().is_empty()).then_some(text)))
        }
        "toolResult" => {
            let name = message
                .get("toolName")
                .and_then(Value::as_str)
                .unwrap_or("tool");
            let failed = message.get("isError").and_then(Value::as_bool) == Some(true);
            Some((
                format!(
                    "tool result: {name} {}",
                    if failed { "failed" } else { "ok" }
                ),
                None,
            ))
        }
        _ => None,
    }
}

fn last_assistant_text(bytes: &[u8]) -> Option<String> {
    String::from_utf8_lossy(bytes)
        .lines()
        .rev()
        .filter_map(render_entry)
        .find_map(|(_, text)| text)
}

/// The offset just past the first newline at or after `from`, `None` when the file ends first.
fn line_end(file: &mut std::fs::File, from: u64) -> std::io::Result<Option<u64>> {
    file.seek(SeekFrom::Start(from))?;
    let mut offset = from;
    let mut chunk = vec![0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut chunk)?;
        if read == 0 {
            return Ok(None);
        }
        if let Some(newline) = chunk[..read].iter().position(|byte| *byte == b'\n') {
            return Ok(Some(offset + newline as u64 + 1));
        }
        offset += read as u64;
    }
}

/// Reads the transcript of `path` from byte `cursor` (omitted = the tail of `max_bytes`, from
/// the first complete entry), at most `max_bytes`, whole lines only.
///
/// # Errors
/// The file cannot be read.
pub fn read_transcript(
    path: &Path,
    cursor: Option<u64>,
    max_bytes: u64,
) -> std::io::Result<TranscriptChunk> {
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    let mut start = cursor
        .unwrap_or_else(|| len.saturating_sub(max_bytes))
        .min(len);
    let take = (len - start).min(max_bytes);
    file.seek(SeekFrom::Start(start))?;
    let mut buffer = vec![0_u8; usize::try_from(take).unwrap_or(usize::MAX)];
    file.read_exact(&mut buffer)?;
    let read_end = start + take;
    if cursor.is_none() && start > 0 {
        match buffer.iter().position(|byte| *byte == b'\n') {
            Some(newline) => {
                buffer.drain(..=newline);
                start += newline as u64 + 1;
            }
            None => buffer.clear(),
        }
    }
    let complete = buffer
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |newline| newline + 1);
    let truncated = len - start > max_bytes;
    buffer.truncate(complete);
    let mut advance = complete as u64;
    let mut rendered: Vec<(String, Option<String>)> = Vec::new();
    if complete == 0 && truncated {
        // The entry at `start` alone is longer than `max_bytes`: step over it whole so the next
        // read starts on an entry boundary. An entry still being written is left for later.
        if let Some(end) = line_end(&mut file, read_end)? {
            advance = end - start;
            rendered.push((
                format!("[one entry of {advance} bytes is larger than max_bytes and was skipped]"),
                None,
            ));
        }
    }
    rendered.extend(
        String::from_utf8_lossy(&buffer)
            .lines()
            .filter_map(render_entry),
    );
    let mut latest_output = rendered.iter().rev().find_map(|(_, text)| text.clone());
    if latest_output.is_none() {
        let from = len.saturating_sub(LATEST_OUTPUT_SCAN_BYTES);
        file.seek(SeekFrom::Start(from))?;
        let mut tail = Vec::new();
        file.read_to_end(&mut tail)?;
        latest_output = last_assistant_text(&tail);
    }
    Ok(TranscriptChunk {
        text: rendered
            .into_iter()
            .map(|(line, _)| line)
            .collect::<Vec<_>>()
            .join("\n"),
        cursor: start + advance,
        truncated,
        latest_output,
    })
}

fn endpoint_of(store: &Store, session_id: &str) -> Option<Endpoint> {
    store
        .endpoints()
        .into_iter()
        .find(|endpoint| endpoint.session_id == session_id)
}

async fn read(env: &ThreadEnv, params: &Value) -> Outcome<ToolOutcome> {
    let target = text_param(params, "thread").ok_or_else(|| invalid("`thread` is required"))?;
    let row = resolve(env, target, lookup(params, true)?)?;
    let max_bytes =
        u64_param(params, "max_bytes", 1, MAX_READ_BYTES)?.unwrap_or(DEFAULT_READ_BYTES);
    let wait_ms = u64_param(params, "wait_ms", 0, MAX_WAIT_MS)?.unwrap_or(0);
    let cursor = match text_param(params, "cursor") {
        None => None,
        Some(cursor) => Some(
            cursor
                .parse::<u64>()
                .map_err(|_| invalid("`cursor` is not a cursor returned by thread_read"))?,
        ),
    };
    let path = row
        .endpoint
        .session_file
        .clone()
        .map(PathBuf::from)
        .ok_or_else(|| io(format!("session {} has no session file", row.id())))?;
    let read_at = |cursor| {
        read_transcript(&path, cursor, max_bytes)
            .map_err(|error| io(format!("cannot read {}: {error}", path.display())))
    };
    let mut chunk = read_at(cursor)?;
    if chunk.text.is_empty() && wait_ms > 0 {
        let start_turn = row.endpoint.turn.clone();
        let from = chunk.cursor;
        let id = row.id().to_owned();
        let store = &env.store;
        let changed = wait_for(Duration::from_millis(wait_ms), || {
            let grown = std::fs::metadata(&path).is_ok_and(|meta| meta.len() > from);
            let turn = endpoint_of(store, &id).and_then(|endpoint| endpoint.turn);
            let turn_ended = start_turn.as_ref().is_some_and(|start| {
                start.running
                    && turn
                        .as_ref()
                        .is_none_or(|now| now.id != start.id || !now.running)
            });
            (grown || turn_ended).then_some(())
        })
        .await;
        if changed.is_some() {
            chunk = read_at(Some(from))?;
        }
    }
    let status = all_rows(&env.store)
        .into_iter()
        .find(|candidate| candidate.id() == row.id())
        .map_or(row.status, |current| current.status);
    Ok(success(json!({
        "thread": row.id(),
        "status": status.as_str(),
        "text": chunk.text,
        "cursor": chunk.cursor.to_string(),
        "truncated": chunk.truncated,
        "latest_output": chunk.latest_output,
    })))
}

/// How `thread_send` delivers.
fn delivery_mode(params: &Value, running: bool) -> Outcome<Mode> {
    match text_param(params, "delivery").unwrap_or("auto") {
        "auto" => Ok(if running { Mode::Steer } else { Mode::FollowUp }),
        "steer" => Ok(Mode::Steer),
        "follow_up" => Ok(Mode::FollowUp),
        other => Err(invalid(format!(
            "unknown delivery {other:?} (auto, steer or follow_up)"
        ))),
    }
}

fn delivered_as(mode: Mode) -> &'static str {
    match mode {
        Mode::Steer => "steer",
        Mode::FollowUp => "follow_up",
    }
}

fn deliver(
    env: &ThreadEnv,
    row: &ThreadRow,
    params: &Value,
    mode: Mode,
) -> Outcome<(Delivery, u32)> {
    let message = message_param(params, "message")?;
    let summary = bounded_text(params, "summary", MAX_SUMMARY_CHARS)?;
    let collapse_key = bounded_text(params, "collapse_key", 200)?;
    if let Some(expected) = text_param(params, "expected_turn_id") {
        let current = row.endpoint.turn.as_ref().map(|turn| turn.id.as_str());
        if current != Some(expected) {
            return Err(fail(
                "turn_mismatch",
                format!(
                    "the target's current turn is {}, not {expected}",
                    current.unwrap_or("none")
                ),
                json!({"thread": row.id(), "turn_id": current}),
            ));
        }
    }
    let hop = env.caller.hop.saturating_add(1);
    if hop > env.max_hops {
        return Err(fail(
            "hop_limit",
            format!(
                "relay limit reached: this message would be hop {hop}, the limit is {}; answer the user instead of relaying further",
                env.max_hops
            ),
            Value::Null,
        ));
    }
    let sender = Sender::Agent {
        session_id: env.caller.session_id.clone(),
        name: env.caller.name.clone(),
    };
    if let Some(key) = collapse_key {
        for (path, pending) in env.store.pending(row.id()) {
            if pending.collapse_key.as_deref() == Some(key) && pending.sender == sender {
                let _ = std::fs::remove_file(path);
            }
        }
    }
    let mut delivery = Delivery::new(message, sender, mode, hop);
    delivery.summary = summary.map(str::to_owned);
    delivery.collapse_key = collapse_key.map(str::to_owned);
    env.store
        .deliver(row.id(), &delivery)
        .map_err(|error| io(format!("could not write the delivery: {error}")))?;
    Ok((delivery, hop))
}

fn send(env: &ThreadEnv, params: &Value) -> Outcome<ToolOutcome> {
    let target = text_param(params, "thread").ok_or_else(|| invalid("`thread` is required"))?;
    let row = resolve(env, target, lookup(params, false)?)?;
    require_live(&row)?;
    let running = row.endpoint.turn.as_ref().is_some_and(|turn| turn.running);
    let mode = delivery_mode(params, running)?;
    let (delivery, hop) = deliver(env, &row, params, mode)?;
    Ok(success(json!({
        "thread": row.id(),
        "delivery_id": delivery.delivery_id,
        "delivered_as": delivered_as(mode),
        "hop": hop,
    })))
}

async fn interrupt(env: &ThreadEnv, params: &Value) -> Outcome<ToolOutcome> {
    let target = text_param(params, "thread").ok_or_else(|| invalid("`thread` is required"))?;
    let row = resolve(env, target, lookup(params, true)?)?;
    require_live(&row)?;
    let turn_id = text_param(params, "turn_id").map(str::to_owned);
    let reply = control(
        env,
        row.id(),
        ControlAction::Interrupt { turn_id },
        env.reply_wait,
    )
    .await?;
    Ok(success(match reply {
        Some(reply) if reply.applied => json!({
            "thread": row.id(),
            "interrupted": reply.data.get("interrupted").and_then(Value::as_bool).unwrap_or(false),
            "background": reply.data.get("background").cloned().unwrap_or_else(|| json!([])),
        }),
        Some(reply) => {
            return Err(fail(
                "turn_mismatch",
                reply.error.unwrap_or_else(|| "not interrupted".into()),
                json!({"thread": row.id()}),
            ));
        }
        None => json!({
            "thread": row.id(),
            "interrupted": false,
            "applied": "pending",
            "background": [],
        }),
    }))
}

async fn close(env: &ThreadEnv, params: &Value) -> Outcome<ToolOutcome> {
    let row = resolve(env, self_or(params), lookup(params, true)?)?;
    require_live(&row)?;
    let force = bool_param(params, "force")?.unwrap_or(false);
    let graceful = bool_param(params, "graceful")?.unwrap_or(false);
    let wait_ms = u64_param(params, "wait_ms", 1, MAX_WAIT_MS)?;
    let pending: Vec<String> = env
        .store
        .pending(row.id())
        .into_iter()
        .map(|(_, delivery)| delivery.delivery_id)
        .collect();
    if !pending.is_empty() && !force {
        return Err(fail(
            "unread_messages",
            format!(
                "session {} has {} unread message(s); pass force: true to drop them",
                row.id(),
                pending.len()
            ),
            json!({"thread": row.id(), "deliveries": pending}),
        ));
    }
    let dropped = if force {
        env.store.drop_pending(row.id())
    } else {
        Vec::new()
    };
    let limit = wait_ms.map_or(env.reply_wait, Duration::from_millis);
    let reply = control(env, row.id(), ControlAction::Close { graceful }, limit).await?;
    let (closed, reason) = match reply {
        Some(reply) if reply.applied => (true, "closed".to_owned()),
        Some(reply) => (false, reply.error.unwrap_or_else(|| "refused".into())),
        None if graceful => (
            false,
            "pending: the session closes when its running turn ends".to_owned(),
        ),
        None => (
            false,
            "pending: the session has not answered yet".to_owned(),
        ),
    };
    Ok(success(json!({
        "thread": row.id(),
        "closed": closed,
        "reason": reason,
        "dropped_deliveries": dropped,
    })))
}

async fn rename(env: &ThreadEnv, params: &Value) -> Outcome<ToolOutcome> {
    let name = bounded_text(params, "name", MAX_NAME_CHARS)?.map(str::to_owned);
    let alias = alias_param(params)?.map(str::to_owned);
    if name.is_none() && alias.is_none() {
        return Err(invalid("pass `name`, `alias` or both"));
    }
    let row = resolve(env, self_or(params), lookup(params, true)?)?;
    if !row.live {
        let endpoint = env
            .store
            .update_known(row.id(), |endpoint| {
                if let Some(name) = &name {
                    endpoint.name = Some(name.clone());
                }
                if let Some(alias) = &alias {
                    endpoint.alias = Some(alias.clone());
                }
            })
            .map_err(|error| io(format!("cannot rename: {error}")))?;
        return Ok(success(json!({
            "thread": row.id(),
            "name": endpoint.name,
            "alias": endpoint.alias,
        })));
    }
    let reply = control(
        env,
        row.id(),
        ControlAction::Rename {
            name: name.clone(),
            alias: alias.clone(),
        },
        env.reply_wait,
    )
    .await?;
    match reply {
        Some(reply) if reply.applied => Ok(success(json!({
            "thread": row.id(),
            "name": reply.data.get("name").cloned().unwrap_or(Value::Null),
            "alias": reply.data.get("alias").cloned().unwrap_or(Value::Null),
        }))),
        Some(reply) => Err(io(reply.error.unwrap_or_else(|| "rename refused".into()))),
        None => Ok(success(json!({
            "thread": row.id(),
            "name": name,
            "alias": alias,
            "applied": "pending",
        }))),
    }
}

fn applied_value(reply: Option<&ControlReply>) -> Value {
    match reply {
        Some(reply) => Value::Bool(reply.applied),
        None => Value::String("pending".into()),
    }
}

async fn set_model(env: &ThreadEnv, params: &Value) -> Outcome<ToolOutcome> {
    let target = text_param(params, "thread").ok_or_else(|| invalid("`thread` is required"))?;
    let model = text_param(params, "model").ok_or_else(|| invalid("`model` is required"))?;
    let provider = text_param(params, "provider").map(str::to_owned);
    let row = resolve(env, target, lookup(params, true)?)?;
    require_live(&row)?;
    let reply = control(
        env,
        row.id(),
        ControlAction::SetModel {
            model: model.to_owned(),
            provider,
        },
        env.reply_wait,
    )
    .await?;
    let mut details = json!({
        "thread": row.id(),
        "model": reply
            .as_ref()
            .and_then(|reply| reply.data.get("model").cloned())
            .unwrap_or_else(|| Value::String(model.to_owned())),
        "applied": applied_value(reply.as_ref()),
    });
    if let Some(error) = reply.and_then(|reply| reply.error) {
        details["error"] = Value::String(error);
    }
    Ok(success(details))
}

async fn set_reasoning(env: &ThreadEnv, params: &Value) -> Outcome<ToolOutcome> {
    let target = text_param(params, "thread").ok_or_else(|| invalid("`thread` is required"))?;
    let level = text_param(params, "level")
        .filter(|level| REASONING_LEVELS.contains(level))
        .ok_or_else(|| {
            invalid(format!(
                "`level` must be one of {}",
                REASONING_LEVELS.join(", ")
            ))
        })?;
    let scope = match text_param(params, "scope").unwrap_or("session") {
        "session" => ReasoningScope::Session,
        "turn" => ReasoningScope::Turn,
        other => {
            return Err(invalid(format!(
                "unknown scope {other:?} (session or turn)"
            )));
        }
    };
    let row = resolve(env, target, lookup(params, true)?)?;
    require_live(&row)?;
    let reply = control(
        env,
        row.id(),
        ControlAction::SetReasoning {
            level: level.to_owned(),
            scope,
        },
        env.reply_wait,
    )
    .await?;
    let mut details = json!({
        "thread": row.id(),
        "level": level,
        "scope": if scope == ReasoningScope::Turn { "turn" } else { "session" },
        "applied": applied_value(reply.as_ref()),
    });
    if let Some(error) = reply.and_then(|reply| reply.error) {
        details["error"] = Value::String(error);
    }
    Ok(success(details))
}

fn archive(env: &ThreadEnv, params: &Value) -> Outcome<ToolOutcome> {
    let target = text_param(params, "thread").ok_or_else(|| invalid("`thread` is required"))?;
    let archived = bool_param(params, "archived")?.unwrap_or(true);
    let row = resolve(env, target, lookup(params, true)?)?;
    env.store
        .set_archived(row.id(), archived)
        .map_err(|error| io(format!("cannot change the archive marker: {error}")))?;
    Ok(success(json!({"thread": row.id(), "archived": archived})))
}

// ---- stage B ---------------------------------------------------------------------------------

/// What a launched session applies at start: its name, alias and first prompt.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Session id of the session that launched it.
    pub from: String,
}

fn boot_path(store: &Store, token: &str, extension: &str) -> PathBuf {
    store
        .root()
        .join("boot")
        .join(format!("{token}.{extension}"))
}

/// Writes the boot spec for `token`.
///
/// # Errors
/// Invalid token or a filesystem error.
pub fn write_boot(store: &Store, token: &str, spec: &BootSpec) -> std::io::Result<()> {
    if !valid_id(token) {
        return Err(std::io::Error::other("invalid boot token"));
    }
    let bytes = serde_json::to_vec_pretty(spec).map_err(std::io::Error::other)?;
    write_atomic(&boot_path(store, token, "json"), &bytes)
}

/// Takes the boot spec of `token` (launched side).
pub fn take_boot(store: &Store, token: &str) -> Option<BootSpec> {
    if !valid_id(token) {
        return None;
    }
    let path = boot_path(store, token, "json");
    let spec = serde_json::from_slice(&std::fs::read(&path).ok()?).ok()?;
    let _ = std::fs::remove_file(&path);
    Some(spec)
}

/// Reports that the session booted with `token` registered as `session_id` (launched side).
///
/// # Errors
/// Invalid token or a filesystem error.
pub fn finish_boot(store: &Store, token: &str, session_id: &str) -> std::io::Result<()> {
    if !valid_id(token) {
        return Err(std::io::Error::other("invalid boot token"));
    }
    write_atomic(&boot_path(store, token, "done"), session_id.as_bytes())
}

fn take_boot_done(store: &Store, token: &str) -> Option<String> {
    let path = boot_path(store, token, "done");
    let id = std::fs::read_to_string(&path).ok()?;
    let _ = std::fs::remove_file(&path);
    let id = id.trim().to_owned();
    valid_id(&id).then_some(id)
}

async fn launch(
    env: &ThreadEnv,
    cwd: PathBuf,
    session_file: Option<PathBuf>,
    spec: &BootSpec,
) -> Outcome<(String, Option<String>)> {
    if !env.caller.can_launch {
        return Err(fail(
            "unsupported",
            "sessions cannot be started from this session (print mode)",
            Value::Null,
        ));
    }
    let Some(launcher) = &env.launcher else {
        return Err(fail(
            "unsupported",
            "no session launcher is available here",
            Value::Null,
        ));
    };
    let token = uuid::Uuid::new_v4().simple().to_string();
    write_boot(&env.store, &token, spec)
        .map_err(|error| io(format!("cannot write the boot record: {error}")))?;
    let request = LaunchSpec {
        cwd,
        boot: token.clone(),
        store_root: env.store.root().to_path_buf(),
        session_file,
        permissions: env.caller.permissions.clone(),
    };
    let launched = launcher.launch(&request).map_err(|error| {
        let _ = take_boot(&env.store, &token);
        io(format!("cannot start the session: {error}"))
    })?;
    if let Some(id) = wait_for(env.boot_wait, || take_boot_done(&env.store, &token)).await {
        return Ok((id, launched.pane));
    }
    let stopped = (launched.abort)();
    let _ = take_boot(&env.store, &token);
    let _ = take_boot_done(&env.store, &token);
    let waited = env.boot_wait.as_secs();
    Err(io(match stopped {
        Ok(()) => format!("the session did not register within {waited} s and was stopped"),
        Err(error) => format!(
            "the session did not register within {waited} s, and stopping it failed: {error}"
        ),
    }))
}

fn create_worktree(cwd: &Path, branch: &str, base: Option<&str>) -> Outcome<PathBuf> {
    let top = workspace_of(cwd);
    if !top.join(".git").exists() {
        return Err(invalid(format!(
            "{} is not inside a git repository",
            cwd.display()
        )));
    }
    let repo = top.file_name().map_or_else(
        || "repo".to_owned(),
        |name| name.to_string_lossy().into_owned(),
    );
    let suffix: String = branch
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let path = top
        .parent()
        .unwrap_or(&top)
        .join(format!("{repo}-{suffix}"));
    let target = path.to_string_lossy().into_owned();
    maho_git::Git::new(&top)
        .run(&[
            "worktree",
            "add",
            "-b",
            branch,
            target.as_str(),
            base.unwrap_or("HEAD"),
        ])
        .map_err(|error| io(format!("git worktree add failed: {error}")))?;
    Ok(path)
}

async fn create(env: &ThreadEnv, params: &Value) -> Outcome<ToolOutcome> {
    let name = bounded_text(params, "name", MAX_NAME_CHARS)?.map(str::to_owned);
    let alias = alias_param(params)?.map(str::to_owned);
    let message = match params.get("message") {
        None | Some(Value::Null) => None,
        Some(_) => Some(message_param(params, "message")?.to_owned()),
    };
    let mut cwd = match text_param(params, "cwd") {
        Some(dir) => env.caller.cwd.join(dir),
        None => env.caller.cwd.clone(),
    };
    if !cwd.is_dir() {
        return Err(invalid(format!("{} is not a directory", cwd.display())));
    }
    if let Some(worktree) = params.get("worktree").filter(|value| !value.is_null()) {
        let branch = text_param(worktree, "branch")
            .ok_or_else(|| invalid("`worktree.branch` is required"))?;
        cwd = create_worktree(&cwd, branch, text_param(worktree, "base"))?;
    }
    let spec = BootSpec {
        name: name.clone(),
        alias: alias.clone(),
        message,
        from: env.caller.session_id.clone(),
    };
    let (id, pane) = launch(env, cwd.clone(), None, &spec).await?;
    Ok(success(json!({
        "thread": id,
        "name": name,
        "alias": alias,
        "cwd": cwd.to_string_lossy(),
        "pane": pane,
    })))
}

async fn handoff(env: &ThreadEnv, params: &Value) -> Outcome<ToolOutcome> {
    let target = text_param(params, "thread").ok_or_else(|| invalid("`thread` is required"))?;
    let fuzzy = match text_param(params, "match").unwrap_or("exact") {
        "exact" => false,
        "fuzzy" => true,
        other => return Err(invalid(format!("unknown match {other:?} (exact or fuzzy)"))),
    };
    let message = message_param(params, "message")?;
    let mut how = lookup(params, false)?;
    how.fuzzy = fuzzy;
    let row = resolve(env, target, how)?;
    let note = "The request now belongs to the other session; stop working on it here.";
    if row.live {
        let (delivery, hop) = deliver(env, &row, params, Mode::FollowUp)?;
        return Ok(success(json!({
            "thread": row.id(),
            "reopened": false,
            "delivery_id": delivery.delivery_id,
            "hop": hop,
            "note": note,
        })));
    }
    let session_file = row
        .endpoint
        .session_file
        .clone()
        .map(PathBuf::from)
        .ok_or_else(|| {
            io(format!(
                "session {} has no session file to reopen",
                row.id()
            ))
        })?;
    let spec = BootSpec {
        name: None,
        alias: None,
        message: Some(message.to_owned()),
        from: env.caller.session_id.clone(),
    };
    let (id, pane) = launch(
        env,
        PathBuf::from(&row.endpoint.cwd),
        Some(session_file),
        &spec,
    )
    .await?;
    Ok(success(json!({
        "thread": id,
        "reopened": true,
        "pane": pane,
        "note": note,
    })))
}
