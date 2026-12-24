//! Native computer use on the shipped desktop engine (`senpi-desktop-engine`).
//!
//! Clean-room (method C) implementation of `docs/cleanroom/specs/tool-integrations.md` section 4
//! with the owner answers in `docs/cleanroom/specs/omo-regressions-decisions.md`. The engine is
//! driven through its MIT JSON-RPC 2.0 over NDJSON protocol (`crates/desktop/senpi-desktop-core`):
//! one `--stdio` child per mhc session, started by `/computer on` and closed by `/computer off`
//! or session shutdown.
//!
//! - [`ComputerSettings`]: the `computer` section of `omo.jsonc`, with its defaults.
//! - [`EngineClient`]: request/response over the child's stdin/stdout; notifications update the
//!   stop state.
//! - [`StopHandle`]: `/computer stop`, which works while an action holds the session.
//! - [`NativeDesktop`]: the per-session state behind `/computer`, the `native` backend of the
//!   `computer` tool and the `computer_actions` tool.
//!
//! The user-only rule: `stopPath.resume` is sent only by [`NativeDesktop::command`] for
//! `/computer resume`; no tool path can resume a latched stop.
use crate::computer::ensure_private_dir;
use crate::extension::{Output, clip, number_param, str_param, string_list};
use crate::interrupt::{self, Call, Calls, DesktopUse, Warn};
use base64::Engine as _;
use maho_ext_api::{AbortSignal, ToolContent, ToolError, ToolPermissionRequest, ToolResult};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::fmt;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

/// Packaged engine executable name (without the platform suffix).
pub const ENGINE_BASENAME: &str = "senpi-desktop-engine";
/// Audit file the engine writes inside the session directory.
pub const AUDIT_FILE_NAME: &str = ".computer-audit.jsonl";
/// The `/computer` subcommands.
pub const SUBCOMMANDS: [&str; 5] = ["on", "off", "status", "stop", "resume"];
pub const USAGE: &str = "Usage: /computer on|off|status|stop|resume";
/// Error code of a `computer_actions` call refused before any input.
pub const INVALID_ARGUMENTS: &str = "COMPUTER_INVALID_ARGUMENTS";
/// Longest `wait` step of `computer_actions`, in milliseconds.
pub const MAX_WAIT_MS: u64 = 30_000;
/// Most steps in one `computer_actions` batch.
pub const MAX_BATCH_STEPS: usize = 50;
/// `native` actions that only read; every other action is input (`exec`).
pub const READ_ACTIONS: &[&str] = &[
    "screenshot",
    "windows",
    "displays",
    "capabilities",
    "status",
    "ax_snapshot",
    "ax_query",
    "ax_element_at",
    "clipboard_read",
];
/// `desktop` actions that only read; every other action is input (`exec`).
const DESKTOP_READ_ACTIONS: &[&str] = &["screenshot", "status", "sandbox_list"];
/// Message of an input action refused because the user stopped computer input.
pub const USER_STOPPED: &str = "The user stopped computer input. Only the user can lift the stop (with /computer resume); wait for them instead of retrying or working around it.";
const NOT_ON: &str =
    "Native computer use is not on. Ask the user to run /computer on; tools cannot turn it on.";
/// Message of a host desktop action of the `desktop` backend refused while computer use is off.
pub const HOST_DESKTOP_OFF: &str =
    "The host desktop needs computer use: ask the user to run /computer on, or start a sandbox.";
const CLOSE_WHILE_STOPPED: &str = "The user stopped computer input, so the desktop engine session stays open. Only the user can lift the stop (with /computer resume); wait for them.";

/// Reason of an action ended by `/computer off`.
pub const TURNED_OFF: &str = "The user turned computer use off while this action was running.";
/// Doubt about an action whose end the engine did not confirm.
const STOP_UNCONFIRMED: &str = "The desktop engine was told to stop the running action but did not confirm that it ended, so it may still finish. /computer stop blocks all further computer input.";

const STOPPED_AGAIN: &str = "Computer input was stopped again after this /computer resume, so it stays stopped. Run /computer resume once more to allow it.";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// Longest wait for one request, whatever the `timeout` or the length of the text to type.
const MAX_REQUEST_TIMEOUT: Duration = Duration::from_secs(300);
/// What each character of a `type` action adds to the wait; the engine allows the same.
const TYPE_TEXT_PER_CHAR: Duration = Duration::from_millis(25);
/// Wait for the engine to close, and for the stop requests it answers at once.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
/// How much of the end of the engine's standard error is kept for error messages.
const ERROR_LOG_BYTES: usize = 8 * 1024;
/// Wait for the rest of an exited engine's standard error (a child of it can keep it open).
const ERROR_LOG_TIMEOUT: Duration = Duration::from_secs(2);
/// Most windows an engine lists.
const WINDOW_LIST_LIMIT: usize = 48;
/// Matches the engine's `HEARTBEAT_INTERVAL_MS` so `host-relay` stays inside the 2 s freshness window.
const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(500);
/// JSON-RPC code of the engine's `Suspended` error (`-32000 - ordinal 15`).
const SUSPENDED_CODE: i64 = -32_015;

/// Whether the host OS can run the desktop engine.
pub fn host_supported() -> bool {
    cfg!(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "windows"
    ))
}

/// The default user stop chord on this OS.
pub fn default_stop_chord() -> &'static str {
    if cfg!(target_os = "macos") {
        "ctrl+alt+cmd+escape"
    } else {
        "ctrl+alt+shift+escape"
    }
}

/// The `computer` section of `omo.jsonc` with its defaults applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComputerSettings {
    pub enabled: bool,
    pub display: String,
    pub max_width: u64,
    pub max_height: u64,
    pub screenshot_max_bytes: u64,
    pub stop_hotkey: String,
    pub allow_host_relay_only_stop: bool,
    pub macos_canary: String,
    pub audit_log: bool,
    pub screenshot_gc: bool,
    pub screenshot_stale_ms: u64,
    pub screenshot_scan_interval_ms: u64,
    pub engine_path: Option<PathBuf>,
    pub cua_adapter: bool,
}

impl Default for ComputerSettings {
    fn default() -> Self {
        Self {
            enabled: host_supported(),
            display: "all".into(),
            max_width: 3840,
            max_height: 2400,
            screenshot_max_bytes: 5_000_000,
            stop_hotkey: default_stop_chord().into(),
            allow_host_relay_only_stop: false,
            macos_canary: "session".into(),
            audit_log: true,
            screenshot_gc: true,
            screenshot_stale_ms: 43_200_000,
            screenshot_scan_interval_ms: 1_800_000,
            engine_path: None,
            cua_adapter: false,
        }
    }
}

impl ComputerSettings {
    /// Settings from an already validated `computer` section (`None`: all defaults).
    pub fn from_section(section: Option<&Value>) -> Self {
        let mut settings = Self::default();
        let Some(section) = section else {
            return settings;
        };
        let flag = |pointer: &str| section.pointer(pointer).and_then(Value::as_bool);
        let number = |pointer: &str| section.pointer(pointer).and_then(Value::as_u64);
        let text = |pointer: &str| {
            section
                .pointer(pointer)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        };
        if let Some(value) = flag("/enabled") {
            settings.enabled = value;
        }
        if let Some(value) = text("/display") {
            settings.display = value;
        }
        if let Some(value) = number("/max_width") {
            settings.max_width = value;
        }
        if let Some(value) = number("/max_height") {
            settings.max_height = value;
        }
        if let Some(value) = number("/screenshot_max_bytes") {
            settings.screenshot_max_bytes = value;
        }
        if let Some(value) = text("/stop_hotkey") {
            settings.stop_hotkey = value;
        }
        if let Some(value) = flag("/allow_host_relay_only_stop") {
            settings.allow_host_relay_only_stop = value;
        }
        if let Some(value) = text("/macos_canary") {
            settings.macos_canary = value;
        }
        if let Some(value) = flag("/audit_log/enabled") {
            settings.audit_log = value;
        }
        if let Some(value) = flag("/screenshot_gc/enabled") {
            settings.screenshot_gc = value;
        }
        if let Some(value) = number("/screenshot_gc/stale_ms") {
            settings.screenshot_stale_ms = value;
        }
        if let Some(value) = number("/screenshot_gc/scan_interval_ms") {
            settings.screenshot_scan_interval_ms = value;
        }
        settings.engine_path = text("/engine_path").map(PathBuf::from);
        if let Some(value) = flag("/cua_adapter") {
            settings.cua_adapter = value;
        }
        settings
    }
}

/// The `session.open` parameters (the engine's `DesktopSessionOptions`) for `settings`. Screenshots
/// too large to return inline are saved in `artifact_dir`.
pub fn session_open_params(
    settings: &ComputerSettings,
    artifact_dir: &Path,
    session_dir: Option<&Path>,
) -> Value {
    let mut params = json!({
        "display": settings.display,
        "macosCanary": settings.macos_canary,
        "allowHostRelayOnlyStop": settings.allow_host_relay_only_stop,
        "artifactDir": artifact_dir,
        "screenshotGc": {
            // With collection off nothing is ever stale.
            "staleMs": if settings.screenshot_gc { settings.screenshot_stale_ms } else { u64::MAX },
            "scanIntervalMs": settings.screenshot_scan_interval_ms,
        },
        "captureCaps": {
            "maxWidth": settings.max_width,
            "maxHeight": settings.max_height,
            "coordinateSafe": false,
            "maxBytes": settings.screenshot_max_bytes,
        },
    });
    if settings.audit_log
        && let Some(dir) = session_dir
    {
        params["auditPath"] = json!(dir.join(AUDIT_FILE_NAME));
    }
    params
}

/// Where the engine executable was found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EngineLocation {
    /// `computer.engine_path`.
    Configured(PathBuf),
    /// Beside the running `mhc` executable.
    BesideExecutable(PathBuf),
    /// Not found; the paths tried, in order.
    Missing(Vec<PathBuf>),
}

pub fn engine_file_name() -> String {
    format!("{ENGINE_BASENAME}{}", std::env::consts::EXE_SUFFIX)
}

/// First hit: `configured` (must exist), then the engine beside the executable.
pub fn locate_engine(configured: Option<&Path>, executable_dir: Option<&Path>) -> EngineLocation {
    let mut tried = Vec::new();
    if let Some(path) = configured {
        if path.is_file() {
            return EngineLocation::Configured(path.to_path_buf());
        }
        tried.push(path.to_path_buf());
    }
    if let Some(dir) = executable_dir {
        let candidate = dir.join(engine_file_name());
        if candidate.is_file() {
            return EngineLocation::BesideExecutable(candidate);
        }
        tried.push(candidate);
    }
    EngineLocation::Missing(tried)
}

fn not_found_text(tried: &[PathBuf]) -> String {
    let tried = if tried.is_empty() {
        "no candidate path".to_owned()
    } else {
        tried
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    format!(
        "The desktop engine was not found (tried: {tried}). Reinstall mhc so that {} sits beside it, or set computer.engine_path.",
        engine_file_name()
    )
}

/// The engine's stdio streams (and its process, when it is one).
pub struct EngineIo {
    pub input: Box<dyn Write + Send>,
    pub output: Box<dyn BufRead + Send>,
    /// The engine's standard error, quoted when it exits on its own.
    pub errors: Option<Box<dyn Read + Send>>,
    pub child: Option<Child>,
}

/// Starts an engine from its executable path.
pub type EngineLauncher = Arc<dyn Fn(&Path) -> Result<EngineIo, String> + Send + Sync>;

/// Reads the `computer` section for a session cwd: `Ok(None)` when absent, `Err` with the
/// offending key paths when the section fails validation.
pub type ComputerSettingsLoader =
    Arc<dyn Fn(&Path) -> Result<Option<Value>, Vec<String>> + Send + Sync>;

/// `senpi-desktop-engine --stdio` as a child process.
pub fn spawn_engine(path: &Path) -> Result<EngineIo, String> {
    let mut child = Command::new(path)
        .arg("--stdio")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("cannot start {}: {error}", path.display()))?;
    let input = child
        .stdin
        .take()
        .ok_or("the engine's stdin is unavailable")?;
    let output = child
        .stdout
        .take()
        .ok_or("the engine's stdout is unavailable")?;
    Ok(EngineIo {
        input: Box::new(input),
        output: Box::new(BufReader::new(output)),
        errors: child
            .stderr
            .take()
            .map(|errors| Box::new(errors) as Box<dyn Read + Send>),
        child: Some(child),
    })
}

/// Host wiring for native computer use.
#[derive(Clone)]
pub struct ComputerConfig {
    pub load: ComputerSettingsLoader,
    /// Directory of the running `mhc` executable (the engine is packaged beside it).
    pub executable_dir: Option<PathBuf>,
    pub launcher: EngineLauncher,
    pub host_supported: bool,
}

impl Default for ComputerConfig {
    fn default() -> Self {
        Self {
            load: Arc::new(|_: &Path| -> Result<Option<Value>, Vec<String>> { Ok(None) }),
            executable_dir: std::env::current_exe()
                .ok()
                .and_then(|path| path.parent().map(Path::to_path_buf)),
            launcher: Arc::new(spawn_engine),
            host_supported: host_supported(),
        }
    }
}

impl fmt::Debug for ComputerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ComputerConfig")
            .field("executable_dir", &self.executable_dir)
            .field("host_supported", &self.host_supported)
            .finish_non_exhaustive()
    }
}

/// A failed engine request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineError {
    pub code: Option<i64>,
    /// The engine's `data.code` (an `ErrorCode` name), when present.
    pub engine_code: Option<String>,
    pub message: String,
}

impl EngineError {
    fn message(message: impl Into<String>) -> Self {
        Self {
            code: None,
            engine_code: None,
            message: message.into(),
        }
    }

    fn from_rpc(error: &Value) -> Self {
        Self {
            code: error.get("code").and_then(Value::as_i64),
            engine_code: error
                .pointer("/data/code")
                .and_then(Value::as_str)
                .map(str::to_owned),
            message: error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("engine error")
                .to_owned(),
        }
    }

    fn is_suspended(&self) -> bool {
        self.code == Some(SUSPENDED_CODE) || self.engine_code.as_deref() == Some("Suspended")
    }

    /// Whether the engine answered that it gave the request up.
    fn is_cancelled(&self) -> bool {
        self.engine_code.as_deref() == Some("Cancelled")
    }

    fn is_stop_path_unavailable(&self) -> bool {
        self.engine_code.as_deref() == Some("StopPathUnavailable")
    }
}

type Reply = Result<Value, EngineError>;

#[derive(Default)]
struct Inbox {
    next_id: u64,
    pending: HashMap<u64, mpsc::Sender<Reply>>,
    /// Latest `StopPathStatus` (from a reply or `stopPath.changed`).
    stop: Option<Value>,
    closed: bool,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The end of what an engine wrote to its standard error.
#[derive(Default)]
struct ErrorLog {
    tail: Vec<u8>,
    ended: bool,
}

/// The request half of an engine connection, shared by everything that talks to one engine.
#[derive(Clone)]
struct EngineLink {
    input: Arc<Mutex<Option<Box<dyn Write + Send>>>>,
    inbox: Arc<Mutex<Inbox>>,
    errors: Arc<(Mutex<ErrorLog>, Condvar)>,
}

impl EngineLink {
    /// Sends one request and waits for its reply. The engine is told to give the request up when the
    /// current tool call is aborted.
    fn call(&self, method: &str, params: Value, timeout: Duration) -> Reply {
        interrupt::check().map_err(EngineError::message)?;
        let (id, receiver) = {
            let mut inbox = lock(&self.inbox);
            if inbox.closed {
                drop(inbox);
                return Err(self.gone());
            }
            inbox.next_id += 1;
            let id = inbox.next_id;
            let (sender, receiver) = mpsc::channel();
            inbox.pending.insert(id, sender);
            (id, receiver)
        };
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if let Err(error) = write_line_to(&self.input, &request) {
            lock(&self.inbox).pending.remove(&id);
            return Err(EngineError::message(self.with_errors(format!(
                "cannot write to the desktop engine: {error}"
            ))));
        }
        // Registered after the request was written: the engine ignores a cancel that comes first.
        let link = self.clone();
        let _cancel = interrupt::on_abort(move || link.cancel(id));
        match receiver.recv_timeout(timeout) {
            Ok(reply) => reply,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                lock(&self.inbox).pending.remove(&id);
                self.cancel(id);
                Err(EngineError::message(format!(
                    "{method} timed out after {:.0}s",
                    timeout.as_secs_f64()
                )))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(self.gone()),
        }
    }

    /// Tells the engine to give a request up. One that is gone has nothing left to stop.
    fn cancel(&self, id: u64) {
        let cancel = json!({"jsonrpc": "2.0", "method": "$/cancel", "params": {"id": id}});
        let _ = write_line_to(&self.input, &cancel);
    }

    fn gone(&self) -> EngineError {
        EngineError::message(self.with_errors("the desktop engine exited".into()))
    }

    /// `message` followed by the end of what an engine that is gone wrote to its standard error.
    fn with_errors(&self, message: String) -> String {
        let (log, ended) = &*self.errors;
        let (log, _) = ended
            .wait_timeout_while(lock(log), ERROR_LOG_TIMEOUT, |log| !log.ended)
            .unwrap_or_else(PoisonError::into_inner);
        let tail = String::from_utf8_lossy(&log.tail);
        // The cut can fall inside a character.
        let tail = tail.trim_start_matches(char::REPLACEMENT_CHARACTER).trim();
        if tail.is_empty() {
            message
        } else {
            format!("{message}: {tail}")
        }
    }

    fn set_stop(&self, status: Value) {
        lock(&self.inbox).stop = Some(status);
    }

    fn exited(&self) -> bool {
        lock(&self.inbox).closed
    }
}

/// A JSON-RPC client over one engine's stdio.
pub struct EngineClient {
    link: EngineLink,
    child: Option<Child>,
    reader: Option<JoinHandle<()>>,
    heartbeat_stop: Arc<(Mutex<bool>, Condvar)>,
    heartbeat: Option<JoinHandle<()>>,
    /// Disconnects when the reader thread has seen the end of the engine's output.
    output_ended: mpsc::Receiver<()>,
    resume_token: String,
    capabilities: Value,
}

impl EngineClient {
    pub fn attach(io: EngineIo) -> Self {
        let link = EngineLink {
            input: Arc::new(Mutex::new(Some(io.input))),
            inbox: Arc::default(),
            errors: Arc::default(),
        };
        let reader_inbox = Arc::clone(&link.inbox);
        let output = io.output;
        let (ended_sender, output_ended) = mpsc::channel::<()>();
        let reader = std::thread::Builder::new()
            .name("computer-engine".into())
            .spawn(move || {
                read_loop(output, &reader_inbox);
                drop(ended_sender);
            })
            .ok();
        // Not joined at the end: a child of the engine can keep the pipe open after it.
        let collecting = io.errors.is_some_and(|errors| {
            let log = Arc::clone(&link.errors);
            std::thread::Builder::new()
                .name("computer-engine-stderr".into())
                .spawn(move || collect_errors(errors, &log))
                .is_ok()
        });
        if !collecting {
            lock(&link.errors.0).ended = true;
        }
        Self {
            link,
            child: io.child,
            reader,
            heartbeat_stop: Arc::new((Mutex::new(false), Condvar::new())),
            heartbeat: None,
            output_ended,
            resume_token: String::new(),
            capabilities: Value::Null,
        }
    }

    /// Starts the periodic `stopPath.heartbeat` loop (waits one interval before the first beat so
    /// `stopPath.start`'s fresh beat stands first).
    fn start_heartbeat(&mut self) {
        self.start_heartbeat_every(HEARTBEAT_INTERVAL);
    }

    fn start_heartbeat_every(&mut self, interval: Duration) {
        if self.heartbeat.is_some() {
            return;
        }
        let link = self.link.clone();
        let stop = Arc::clone(&self.heartbeat_stop);
        self.heartbeat = std::thread::Builder::new()
            .name("computer-engine-heartbeat".into())
            .spawn(move || heartbeat_loop(&link.input, &link.inbox, &stop, interval))
            .ok();
    }

    fn stop_heartbeat(&mut self) {
        let (stopped, wake) = &*self.heartbeat_stop;
        *lock(stopped) = true;
        wake.notify_all();
        if let Some(heartbeat) = self.heartbeat.take() {
            let _ = heartbeat.join();
        }
    }

    /// Sends one request and waits for its reply.
    pub fn call(&self, method: &str, params: Value, timeout: Duration) -> Reply {
        self.link.call(method, params, timeout)
    }

    fn set_stop(&self, status: Value) {
        self.link.set_stop(status);
    }

    /// Latest stop status the engine reported.
    pub fn stop_status(&self) -> Option<Value> {
        lock(&self.link.inbox).stop.clone()
    }

    /// Whether the engine's output has ended.
    pub fn exited(&self) -> bool {
        self.link.exited()
    }

    /// Closes the session, ends the engine and reports how it exited, with the end of its standard
    /// error when it did not close by itself.
    pub fn shutdown(self) -> Option<String> {
        interrupt::cleanup(|| self.close())
    }

    fn close(mut self) -> Option<String> {
        self.stop_heartbeat();
        let failed = self.exited()
            || self
                .call("session.close", json!({}), CLOSE_TIMEOUT)
                .is_err();
        let exit = self.finish()?;
        Some(if failed {
            self.link.with_errors(exit)
        } else {
            exit
        })
    }

    fn finish(&mut self) -> Option<String> {
        self.stop_heartbeat();
        // End of input makes a stdio engine exit.
        lock(&self.link.input).take();
        let exit = self.child.take().map(|child| {
            let ended = self.reader.is_some() && output_ends(&self.output_ended);
            reap(child, ended)
        });
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        exit
    }
}

impl Drop for EngineClient {
    fn drop(&mut self) {
        self.finish();
    }
}

/// Keeps the last [`ERROR_LOG_BYTES`] of the engine's standard error until it ends.
fn collect_errors(mut errors: Box<dyn Read + Send>, log: &(Mutex<ErrorLog>, Condvar)) {
    let (log, ended) = log;
    let mut chunk = [0; 1024];
    loop {
        match errors.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                let mut log = lock(log);
                log.tail.extend_from_slice(&chunk[..read]);
                let excess = log.tail.len().saturating_sub(ERROR_LOG_BYTES);
                log.tail.drain(..excess);
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    lock(log).ended = true;
    ended.notify_all();
}

fn write_line_to(
    input: &Mutex<Option<Box<dyn Write + Send>>>,
    message: &Value,
) -> std::io::Result<()> {
    let mut guard = lock(input);
    let writer = guard.as_mut().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::BrokenPipe, "engine input closed")
    })?;
    let mut line = message.to_string();
    line.push('\n');
    writer.write_all(line.as_bytes())?;
    writer.flush()
}

fn heartbeat_loop(
    input: &Mutex<Option<Box<dyn Write + Send>>>,
    inbox: &Mutex<Inbox>,
    stop: &(Mutex<bool>, Condvar),
    interval: Duration,
) {
    let (stopped, wake) = stop;
    let mut guard = lock(stopped);
    loop {
        let (next, _) = wake
            .wait_timeout_while(guard, interval, |done| !*done)
            .unwrap_or_else(PoisonError::into_inner);
        guard = next;
        if *guard {
            return;
        }
        drop(guard);
        let id = {
            let mut inbox = lock(inbox);
            if inbox.closed {
                return;
            }
            inbox.next_id += 1;
            inbox.next_id
        };
        let beat =
            json!({"jsonrpc": "2.0", "id": id, "method": "stopPath.heartbeat", "params": {}});
        if write_line_to(input, &beat).is_err() {
            return;
        }
        guard = lock(stopped);
    }
}

/// Whether the engine's output ends within the grace period (a stdio engine closes it on exit).
fn output_ends(output_ended: &mpsc::Receiver<()>) -> bool {
    matches!(
        output_ended.recv_timeout(CLOSE_TIMEOUT),
        Err(mpsc::RecvTimeoutError::Disconnected)
    )
}

/// Collects the exit status of an engine whose input is closed; one whose output did not end in
/// the grace period is killed first.
fn reap(mut child: Child, output_ended: bool) -> String {
    if !output_ended {
        let _ = child.kill();
    }
    child
        .wait()
        .map(describe_exit)
        .unwrap_or_else(|error| format!("unknown ({error})"))
}

fn describe_exit(status: std::process::ExitStatus) -> String {
    status.code().map_or_else(
        || "killed by a signal".to_owned(),
        |code| format!("code {code}"),
    )
}

fn read_loop(mut output: Box<dyn BufRead + Send>, inbox: &Mutex<Inbox>) {
    let mut line = String::new();
    loop {
        line.clear();
        match output.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let Ok(message) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        if let Some(method) = message.get("method").and_then(Value::as_str) {
            if message.get("id").is_none() {
                notification(method, message.get("params"), inbox);
            }
            continue;
        }
        let Some(id) = message.get("id").and_then(Value::as_u64) else {
            continue;
        };
        let reply = match message.get("error") {
            Some(error) => Err(EngineError::from_rpc(error)),
            None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
        };
        if let Some(sender) = lock(inbox).pending.remove(&id) {
            let _ = sender.send(reply);
        }
    }
    let mut inbox = lock(inbox);
    inbox.closed = true;
    inbox.pending.clear();
}

fn notification(method: &str, params: Option<&Value>, inbox: &Mutex<Inbox>) {
    match method {
        "stopPath.changed" => {
            if let Some(status) = params {
                lock(inbox).stop = Some(status.clone());
            }
        }
        "engine.log" => {
            let level = params
                .and_then(|params| params.get("level"))
                .and_then(Value::as_str)
                .unwrap_or("info");
            if level != "debug" {
                let message = params
                    .and_then(|params| params.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                maho_ext_api::diagnostic(&format!("computer engine [{level}]: {message}"));
            }
        }
        // The engine writes its own audit file.
        _ => {}
    }
}

/// A `/computer` reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandReply {
    Info(String),
    Warning(String),
}

impl CommandReply {
    pub fn text(&self) -> &str {
        match self {
            Self::Info(text) | Self::Warning(text) => text,
        }
    }
}

#[derive(Default)]
struct StopState {
    /// A latched stop mhc remembers across `/computer off`/`on` until the user resumes.
    reason: Option<String>,
    /// How many times the user ran `/computer stop`.
    stops: u64,
    /// The running engine.
    engine: Option<EngineLink>,
}

/// The user's stop, usable while an action holds the session: `/computer stop` has to interrupt
/// that action, not wait for it.
#[derive(Clone)]
pub struct StopHandle {
    /// Why this session has no computer use, when it has none.
    unavailable: Option<String>,
    state: Arc<Mutex<StopState>>,
}

impl StopHandle {
    /// `/computer stop`: blocks new input, then has the engine interrupt what it is doing.
    pub fn stop(&self) -> CommandReply {
        if let Some(reason) = &self.unavailable {
            return CommandReply::Warning(reason.clone());
        }
        let engine = {
            let mut state = lock(&self.state);
            state.stops += 1;
            state
                .reason
                .get_or_insert_with(|| "stopped with /computer stop".into());
            state.engine.clone()
        };
        if let Some(engine) = engine {
            match engine.call("stopPath.stop", json!({"source": "api"}), CLOSE_TIMEOUT) {
                Ok(status) => engine.set_stop(status),
                // Nothing runs in an engine that is gone.
                Err(_) if engine.exited() => {}
                Err(error) => {
                    return CommandReply::Warning(format!(
                        "New computer input is blocked, but the desktop engine did not confirm the stop ({}), so an action that is already running may still finish.",
                        error.message
                    ));
                }
            }
        }
        CommandReply::Info(
            "Computer input is stopped. The agent cannot lift the stop; run /computer resume when you want to allow input again.".into(),
        )
    }

    /// How many times the user ran `/computer stop` so far.
    pub fn stops(&self) -> u64 {
        lock(&self.state).stops
    }

    fn reason(&self) -> Option<String> {
        lock(&self.state).reason.clone()
    }

    fn latch(&self, reason: String) {
        lock(&self.state).reason.get_or_insert(reason);
    }

    /// Lifts the stop unless the user stopped again since `stops_seen`. Returns whether it did.
    fn lift(&self, stops_seen: u64) -> bool {
        let mut state = lock(&self.state);
        if state.stops != stops_seen {
            return false;
        }
        state.reason = None;
        true
    }

    /// Makes `engine` the one to stop. Returns whether a stop is latched already.
    fn attach(&self, engine: EngineLink) -> bool {
        let mut state = lock(&self.state);
        state.engine = Some(engine);
        state.reason.is_some()
    }

    fn detach(&self) {
        lock(&self.state).engine = None;
    }
}

/// Per-session native computer use.
pub struct NativeDesktop {
    config: ComputerConfig,
    /// Owner-only folder for screenshots too large to return inline.
    artifact_dir: PathBuf,
    settings: Result<ComputerSettings, Vec<String>>,
    on: bool,
    engine: Option<EngineClient>,
    session_dir: Option<PathBuf>,
    last_exit: Option<String>,
    stop: StopHandle,
    /// Latest capture frame per target, so pointer coordinates are screenshot pixels.
    frames: HashMap<String, String>,
    active: Arc<AtomicBool>,
    /// Wait for the engine to confirm that a cancelled action ended.
    stop_timeout: Duration,
}

impl NativeDesktop {
    /// Reads the settings once, for the session at `cwd`.
    pub fn new(config: ComputerConfig, artifact_dir: PathBuf, cwd: &Path) -> Self {
        let settings =
            (config.load)(cwd).map(|section| ComputerSettings::from_section(section.as_ref()));
        let stop = StopHandle {
            unavailable: unavailable(config.host_supported, &settings),
            state: Arc::default(),
        };
        Self {
            config,
            artifact_dir,
            settings,
            on: false,
            engine: None,
            session_dir: None,
            last_exit: None,
            stop,
            frames: HashMap::new(),
            active: Arc::new(AtomicBool::new(false)),
            stop_timeout: CLOSE_TIMEOUT,
        }
    }

    pub fn settings(&self) -> Option<&ComputerSettings> {
        self.settings.as_ref().ok()
    }

    /// Whether `/computer` should be registered on this host.
    pub fn host_supported(&self) -> bool {
        self.config.host_supported
    }

    /// Whether `computer_actions` is offered.
    pub fn cua_adapter(&self) -> bool {
        self.settings()
            .is_some_and(|settings| settings.enabled && settings.cua_adapter)
    }

    pub fn is_on(&self) -> bool {
        self.on
    }

    /// Shared "computer use is on" flag (read by the permission parser without the session lock).
    pub fn active_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.active)
    }

    /// The handle behind `/computer stop`; it does not need this session's lock.
    pub fn stop_handle(&self) -> StopHandle {
        self.stop.clone()
    }

    fn set_on(&mut self, on: bool) {
        self.on = on;
        self.active.store(on, Ordering::SeqCst);
    }

    fn unavailable(&self) -> Option<String> {
        self.stop.unavailable.clone()
    }

    /// Runs `/computer <args>`. `session_dir` receives the audit file.
    pub fn command(&mut self, args: &str, session_dir: Option<&Path>) -> CommandReply {
        self.command_after(self.stop.stops(), args, session_dir)
    }

    /// [`Self::command`] for a command the user gave when `stops_seen` stops had been made. It may
    /// have waited for a running action since, and a stop from that time outranks its `resume`.
    pub fn command_after(
        &mut self,
        stops_seen: u64,
        args: &str,
        session_dir: Option<&Path>,
    ) -> CommandReply {
        let word = args.trim();
        let word = if word.is_empty() { "status" } else { word };
        if !SUBCOMMANDS.contains(&word) {
            return CommandReply::Warning(format!("Unknown /computer argument {word:?}. {USAGE}"));
        }
        if let Some(reason) = self.unavailable() {
            return CommandReply::Warning(reason);
        }
        if let Some(dir) = session_dir {
            self.session_dir = Some(dir.to_path_buf());
        }
        match word {
            "on" => self.turn_on(),
            "off" => self.turn_off(),
            "stop" => self.stop.stop(),
            "resume" => self.resume_input(stops_seen),
            _ => self.status(),
        }
    }

    fn chord(&self) -> String {
        self.settings().map_or_else(
            || default_stop_chord().to_owned(),
            |settings| settings.stop_hotkey.clone(),
        )
    }

    fn turn_on(&mut self) -> CommandReply {
        if let Err(error) = self.ensure_engine() {
            return CommandReply::Warning(error);
        }
        self.set_on(true);
        let (mut text, mut degraded) = match self.powerless_reason() {
            Some(reason) => (
                format!(
                    "Computer use is on, but the desktop engine cannot control this desktop: {reason}\nOnce this is fixed, run /computer off and then /computer on."
                ),
                true,
            ),
            None => self.ready_text(),
        };
        let denied = self.denied_permissions();
        if !denied.is_empty() {
            degraded = true;
            text.push_str(&format!("\nPermissions denied: {}.", denied.join(", ")));
        }
        if let Some(reason) = self.stop.reason() {
            text.push_str(&format!(
                "\nInput is still stopped ({reason}); run /computer resume to allow it."
            ));
        }
        if degraded {
            CommandReply::Warning(text)
        } else {
            CommandReply::Info(text)
        }
    }

    /// Why the running engine can neither see nor control the desktop; `None` when it can.
    fn powerless_reason(&self) -> Option<String> {
        let engine = self.engine.as_ref()?;
        let backend = engine.capabilities.get("backend").and_then(Value::as_str);
        let lacks =
            |key: &str| engine.capabilities.get(key).and_then(Value::as_bool) == Some(false);
        if backend != Some("unavailable") && !(lacks("capture") && lacks("input")) {
            return None;
        }
        // The capabilities carry no reason; a request to a backend that did not start does.
        Some(match engine.call("displays", json!({}), REQUEST_TIMEOUT) {
            Err(error) => error.message,
            Ok(_) => "it can neither capture the screen nor send input.".into(),
        })
    }

    fn denied_permissions(&self) -> Vec<&'static str> {
        [
            ("capturePermission", "screen capture"),
            ("inputPermission", "input"),
            ("axPermission", "accessibility"),
        ]
        .into_iter()
        .filter(|(key, _)| {
            self.engine
                .as_ref()
                .and_then(|engine| engine.capabilities.get(key))
                .and_then(Value::as_str)
                == Some("denied")
        })
        .map(|(_, name)| name)
        .collect()
    }

    /// The `/computer on` reply for a working engine, and whether its stop path is degraded.
    fn ready_text(&self) -> (String, bool) {
        let backend = self
            .engine
            .as_ref()
            .and_then(|engine| engine.capabilities.get("backend"))
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let status = self.engine.as_ref().and_then(EngineClient::stop_status);
        let kind = status
            .as_ref()
            .and_then(|status| status.get("stopPath"))
            .and_then(Value::as_str);
        let detail = status.as_ref().and_then(optional_reason);
        let degraded = matches!(kind, Some(kind) if kind != "global")
            || (detail.is_some() && !status.as_ref().is_some_and(is_suspended));
        let how = if degraded {
            "Run /computer stop".to_owned()
        } else {
            format!("Press {}", self.chord())
        };
        let mut text = format!(
            "Computer use is on (engine backend: {backend}). {how} at any moment to stop computer input; only you can lift the stop, with /computer resume."
        );
        if degraded {
            let detail_text = detail
                .map(|reason| format!(" ({reason})"))
                .unwrap_or_default();
            text.push_str(&format!(
                "\nWarning: stop path is {}{detail_text}; the global stop chord is not active.",
                kind.unwrap_or("none")
            ));
            if let Some(advice) =
                detail.and_then(|reason| relay_only_advice(reason, cfg!(target_os = "linux")))
            {
                text.push(' ');
                text.push_str(advice);
            }
        }
        (text, degraded)
    }

    fn turn_off(&mut self) -> CommandReply {
        self.close_engine();
        self.set_on(false);
        let mut text = "Computer use is off.".to_owned();
        if self.stop.reason().is_some() {
            text.push_str(" The input stop stays in place until you run /computer resume.");
        }
        CommandReply::Info(text)
    }

    /// Whether a stop is latched. A stop the engine reports (now, or earlier in a notification)
    /// is copied into the stop handle so it outlives the engine; when the engine cannot answer, the
    /// last status it reported decides.
    fn stop_latched(&mut self) -> bool {
        if let Some(engine) = self.engine.as_ref() {
            if !engine.exited()
                && let Ok(status) = engine.call("stopPath.status", json!({}), CLOSE_TIMEOUT)
            {
                engine.set_stop(status);
            }
            if let Some(status) = engine.stop_status().filter(is_suspended) {
                self.stop.latch(stop_reason(&status));
            }
        }
        self.stop.reason().is_some()
    }

    /// Ends the engine session, first carrying a stop it latched over into the stop handle. An abort
    /// of the current tool call does not leave it half closed.
    fn close_engine(&mut self) {
        interrupt::cleanup(|| self.stop_latched());
        self.stop.detach();
        if let Some(engine) = self.engine.take() {
            self.last_exit = engine.shutdown().or(self.last_exit.take());
        }
        self.frames.clear();
    }

    /// Starts the engine session unless one is running.
    fn ensure_engine(&mut self) -> Result<(), String> {
        if self.engine.as_ref().is_some_and(|engine| !engine.exited()) {
            return Ok(());
        }
        self.close_engine();
        let settings = self
            .settings
            .clone()
            .map_err(|paths| format!("computer settings are invalid: {}", paths.join(", ")))?;
        let path = match locate_engine(
            settings.engine_path.as_deref(),
            self.config.executable_dir.as_deref(),
        ) {
            EngineLocation::Configured(path) | EngineLocation::BesideExecutable(path) => path,
            EngineLocation::Missing(tried) => return Err(not_found_text(&tried)),
        };
        ensure_private_dir(&self.artifact_dir)?;
        let io = (self.config.launcher)(&path)?;
        let mut engine = EngineClient::attach(io);
        if let Err(error) = open_session(
            &mut engine,
            &settings,
            &self.artifact_dir,
            self.session_dir.as_deref(),
        ) {
            self.last_exit = engine.shutdown();
            return Err(format!(
                "The desktop engine did not start: {}",
                error.message
            ));
        }
        if self.stop.attach(engine.link.clone()) {
            // Re-latch the stop the user has not lifted yet, also in an aborted call.
            let stopped = interrupt::cleanup(|| {
                engine.call("stopPath.stop", json!({"source": "api"}), REQUEST_TIMEOUT)
            });
            if let Ok(status) = stopped {
                engine.set_stop(status);
            }
        }
        self.engine = Some(engine);
        Ok(())
    }

    fn engine_state(&mut self) -> String {
        match self.engine.as_ref().map(EngineClient::exited) {
            Some(false) => "running".into(),
            Some(true) => {
                self.close_engine();
                format!(
                    "exited ({})",
                    self.last_exit.as_deref().unwrap_or("unknown status")
                )
            }
            None => match &self.last_exit {
                Some(exit) => format!("not running (last exit: {exit})"),
                None => "not started".into(),
            },
        }
    }

    fn status(&mut self) -> CommandReply {
        let mut lines = vec![
            "Computer use: enabled".to_owned(),
            format!("State: {}", if self.on { "on" } else { "off" }),
            format!("Engine: {}", self.engine_state()),
        ];
        let settings = self.settings.clone().unwrap_or_default();
        let location = locate_engine(
            settings.engine_path.as_deref(),
            self.config.executable_dir.as_deref(),
        );
        let missing = match &location {
            EngineLocation::Configured(path) => {
                lines.push(format!(
                    "Engine path: {} (from computer.engine_path)",
                    path.display()
                ));
                false
            }
            EngineLocation::BesideExecutable(path) => {
                lines.push(format!("Engine path: {} (beside mhc)", path.display()));
                false
            }
            EngineLocation::Missing(tried) => {
                lines.push(not_found_text(tried));
                true
            }
        };
        let mut status = None;
        if let Some(engine) = self.engine.as_mut() {
            if let Ok(fresh) = engine.call("stopPath.status", json!({}), REQUEST_TIMEOUT) {
                engine.set_stop(fresh);
            }
            status = engine.stop_status();
        }
        let kind = status
            .as_ref()
            .and_then(|status| status.get("stopPath"))
            .and_then(Value::as_str)
            .unwrap_or("none");
        let reason_suffix = status
            .as_ref()
            .and_then(optional_reason)
            .filter(|_| !status.as_ref().is_some_and(is_suspended))
            .map(|reason| format!(" ({reason})"))
            .unwrap_or_default();
        lines.push(format!(
            "Stop path: {kind}{reason_suffix}{}; stop chord {}",
            if self.engine.is_none() {
                " (engine not running)"
            } else {
                ""
            },
            self.chord()
        ));
        if let Some(status) = &status
            && is_suspended(status)
        {
            self.stop.latch(stop_reason(status));
        }
        match self.stop.reason() {
            Some(reason) => lines.push(format!(
                "Input: stopped ({reason}); run /computer resume to allow it"
            )),
            None => lines.push("Input: not stopped".into()),
        }
        if cfg!(target_os = "macos") {
            lines.push(self.macos_permissions());
        }
        let text = lines.join("\n");
        if missing {
            CommandReply::Warning(text)
        } else {
            CommandReply::Info(text)
        }
    }

    fn macos_permissions(&self) -> String {
        let Some(capabilities) = self
            .engine
            .as_ref()
            .map(|engine| &engine.capabilities)
            .filter(|capabilities| capabilities.is_object())
        else {
            return "macOS permissions (Screen Recording, Accessibility): unknown until /computer on".into();
        };
        let granted = |key: &str| capabilities.get(key).and_then(Value::as_str) == Some("granted");
        let mut missing = Vec::new();
        if !granted("capturePermission") {
            missing.push("Screen Recording");
        }
        if !granted("axPermission") || !granted("inputPermission") {
            missing.push("Accessibility");
        }
        if missing.is_empty() {
            "macOS permissions: Screen Recording and Accessibility granted".into()
        } else {
            format!(
                "macOS permissions missing: {} (grant them to the app you launch mhc from)",
                missing.join(", ")
            )
        }
    }

    fn resume_input(&mut self, stops_seen: u64) -> CommandReply {
        let engine_latched = self
            .engine
            .as_ref()
            .and_then(EngineClient::stop_status)
            .is_some_and(|status| is_suspended(&status));
        if self.stop.reason().is_none() && !engine_latched {
            return CommandReply::Info("Nothing to resume: computer input is not stopped.".into());
        }
        if self.stop.stops() != stops_seen {
            return CommandReply::Warning(STOPPED_AGAIN.into());
        }
        if let Some(engine) = self.engine.as_mut().filter(|engine| !engine.exited()) {
            let token = engine.resume_token.clone();
            match engine.call("stopPath.resume", json!({"token": token}), REQUEST_TIMEOUT) {
                Ok(status) => engine.set_stop(status),
                Err(error) => {
                    return CommandReply::Warning(format!(
                        "Could not resume computer input: {}",
                        error.message
                    ));
                }
            }
        }
        if self.stop.lift(stops_seen) {
            CommandReply::Info("Computer input is resumed.".into())
        } else {
            CommandReply::Warning(STOPPED_AGAIN.into())
        }
    }

    /// Refuses input while a stop is latched (asks the engine for its current state).
    fn input_guard(&mut self) -> Result<(), String> {
        if self.stop.reason().is_some() {
            return Err(USER_STOPPED.into());
        }
        let engine = self
            .engine
            .as_mut()
            .ok_or("the desktop engine is not running")?;
        let status = engine
            .call("stopPath.status", json!({}), REQUEST_TIMEOUT)
            .map_err(|error| error.message)?;
        engine.set_stop(status.clone());
        if is_suspended(&status) {
            self.stop.latch(stop_reason(&status));
            return Err(USER_STOPPED.into());
        }
        Ok(())
    }

    /// Refuses an action of the `desktop` backend on the host desktop unless computer use is on and
    /// not stopped. The engine must run too: it is what listens for the user's stop chord.
    pub fn host_desktop_guard(&mut self) -> Result<(), String> {
        if let Some(reason) = self.unavailable() {
            return Err(reason);
        }
        if !self.on {
            return Err(HOST_DESKTOP_OFF.into());
        }
        self.ensure_engine()?;
        self.input_guard()?;
        interrupt::uses_desktop(DesktopUse::Daemon);
        Ok(())
    }

    /// Runs one `native` backend action of the `computer` tool.
    pub fn run(&mut self, action: &str, params: &Value) -> Result<Output, String> {
        if let Some(reason) = self.unavailable() {
            return Err(reason);
        }
        if !self.on {
            return Err(NOT_ON.into());
        }
        interrupt::uses_desktop(DesktopUse::Engine);
        if action == "close" {
            if self.stop_latched() {
                return Err(CLOSE_WHILE_STOPPED.into());
            }
            self.close_engine();
            return Ok(text_output(
                "Closed the desktop engine session. Computer use stays on; the next native action starts a new session.",
            ));
        }
        let timeout = request_timeout(action, params)?;
        self.ensure_engine()?;
        if !READ_ACTIONS.contains(&action) {
            self.input_guard()?;
        }
        let target = str_param(params, "window").unwrap_or_else(|| "desktop".to_owned());
        let frames = &mut self.frames;
        let engine = self
            .engine
            .as_mut()
            .ok_or("the desktop engine is not running")?;
        let outcome = engine_action(engine, frames, action, &target, params, timeout);
        match outcome {
            Ok(output) => Ok(output),
            Err(error) if error.is_suspended() => {
                self.stop.latch("stopped by the user".into());
                Err(USER_STOPPED.into())
            }
            Err(error) if error.is_cancelled() && interrupt::is_aborted() => {
                if !READ_ACTIONS.contains(&action) {
                    self.confirm_stopped();
                }
                Err(error.message)
            }
            Err(error) if error.is_stop_path_unavailable() => Err(blocked_input_text(
                &error.message,
                cfg!(target_os = "linux"),
            )),
            Err(error) => Err(error.message),
        }
    }

    /// Waits until a cancelled action has ended. The engine answers a cancel before the action has
    /// stopped, but it serves requests one by one, so its next answer comes after it.
    fn confirm_stopped(&self) {
        let Some(engine) = self.engine.as_ref() else {
            return;
        };
        let answered = interrupt::cleanup(|| engine.call("displays", json!({}), self.stop_timeout));
        // An error the engine answered is an answer, and nothing runs in an engine that is gone.
        if answered.is_err_and(|error| error.code.is_none()) && !engine.exited() {
            interrupt::doubt(STOP_UNCONFIRMED);
        }
    }

    /// Between `computer_actions` steps: computer use is still on and no stop is latched (as far
    /// as the engine already reported; no request is made).
    fn cua_gate(&mut self) -> Result<(), String> {
        if let Some(reason) = self.unavailable() {
            return Err(reason);
        }
        if !self.on {
            return Err(NOT_ON.into());
        }
        if let Some(status) = self
            .engine
            .as_ref()
            .and_then(EngineClient::stop_status)
            .filter(is_suspended)
        {
            self.stop.latch(stop_reason(&status));
        }
        if self.stop.reason().is_some() {
            return Err(USER_STOPPED.into());
        }
        Ok(())
    }

    /// One `computer_actions` step other than `wait` (the driver waits without the lock).
    fn cua_step(&mut self, step: &Value) -> Result<Output, String> {
        let action = step
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let number = |key: &str| step.get(key).cloned().unwrap_or(Value::Null);
        let mut native = Map::new();
        if let Some(timeout) = step.get("timeout") {
            native.insert("timeout".into(), timeout.clone());
        }
        let native_action = match action {
            "click" | "double_click" | "move" => {
                native.insert("x".into(), number("x"));
                native.insert("y".into(), number("y"));
                if let Some(button) = step.get("button") {
                    native.insert("button".into(), button.clone());
                }
                action
            }
            "drag" => {
                native.insert(
                    "path".into(),
                    json!([{"x": number("x"), "y": number("y")}, {"x": number("to_x"), "y": number("to_y")}]),
                );
                if let Some(button) = step.get("button") {
                    native.insert("button".into(), button.clone());
                }
                "drag"
            }
            "scroll" => {
                native.insert("x".into(), number("x"));
                native.insert("y".into(), number("y"));
                native.insert(
                    "dx".into(),
                    step.get("scroll_x").cloned().unwrap_or(json!(0)),
                );
                native.insert(
                    "dy".into(),
                    step.get("scroll_y").cloned().unwrap_or(json!(0)),
                );
                "scroll"
            }
            "type" => {
                native.insert("text".into(), number("text"));
                "type"
            }
            "keypress" => {
                let keys = string_list(step, "keys");
                native.insert("chord_keys".into(), json!(keys));
                "key"
            }
            "screenshot" => "screenshot",
            other => return Err(format!("unknown computer_actions step {other:?}")),
        };
        let output = self.run(native_action, &Value::Object(native))?;
        self.after_cua(step, output)
    }

    fn after_cua(&mut self, step: &Value, mut output: Output) -> Result<Output, String> {
        let action = step
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if action != "screenshot"
            && step.get("include_screenshot").and_then(Value::as_bool) == Some(true)
        {
            let shot = self.run("screenshot", &json!({}))?;
            output.text.push('\n');
            output.text.push_str(&shot.text);
            output.image_png = shot.image_png;
        }
        Ok(output)
    }

    /// Ends the engine at session shutdown.
    pub fn shutdown(&mut self) {
        self.close_engine();
        self.set_on(false);
    }
}

/// Why a session with these settings has no computer use, when it has none.
fn unavailable(
    host_supported: bool,
    settings: &Result<ComputerSettings, Vec<String>>,
) -> Option<String> {
    if !host_supported {
        return Some("Computer use is not supported on this operating system (Linux, macOS and Windows only).".into());
    }
    match settings {
        Err(paths) => Some(format!(
            "Computer use is unavailable because its settings are invalid: {}. Fix them in omo.jsonc and start a new session.",
            paths.join(", ")
        )),
        Ok(settings) if !settings.enabled => Some(
            "Computer use is turned off by computer.enabled = false. Set computer.enabled to true in omo.jsonc and start a new session.".into(),
        ),
        Ok(_) => None,
    }
}

/// What to do on Linux when input is blocked because no global stop key exists.
fn relay_only_advice(reason: &str, linux: bool) -> Option<&'static str> {
    (linux && matches!(reason, "host-relay-not-allowed" | "no-global-listener")).then_some(
        "This desktop gave mhc no global stop key (GNOME before 48 has no portal for one), so only /computer stop could stop input, and input stays blocked. To accept that, set computer.allow_host_relay_only_stop to true in omo.jsonc and start a new session.",
    )
}

/// The error of an input action the engine refused because no stop path is usable.
fn blocked_input_text(reason: &str, linux: bool) -> String {
    let mut text =
        format!("Computer input is blocked because the user could not stop it ({reason}).");
    if let Some(advice) = relay_only_advice(reason, linux) {
        text.push(' ');
        text.push_str(advice);
        text.push_str(" That is the user's decision: ask them instead of changing the setting.");
    }
    text
}

/// How long to wait for `action`: its `timeout`, or a default that grows with the text to type.
fn request_timeout(action: &str, params: &Value) -> Result<Duration, String> {
    if let Some(seconds) = number_param(params, "timeout").filter(|seconds| *seconds > 0.0) {
        return Ok(Duration::from_secs_f64(
            seconds.min(MAX_REQUEST_TIMEOUT.as_secs_f64()),
        ));
    }
    let chars = match params.get("text").and_then(Value::as_str) {
        Some(text) if action == "type" => text.chars().count(),
        _ => 0,
    };
    let typing = TYPE_TEXT_PER_CHAR.saturating_mul(u32::try_from(chars).unwrap_or(u32::MAX));
    let timeout = REQUEST_TIMEOUT.saturating_add(typing);
    if timeout > MAX_REQUEST_TIMEOUT {
        return Err(format!(
            "text is too long to type ({chars} characters); use ax_set_value or clipboard_write"
        ));
    }
    Ok(timeout)
}

/// A `computer_actions` call on the desktop inside `shared`.
struct CuaCall<'a, T> {
    shared: Arc<Mutex<T>>,
    desktop: fn(&mut T) -> &mut NativeDesktop,
    call: Call,
    signal: &'a AbortSignal,
    warn: &'a Warn,
}

impl<T: Send + 'static> CuaCall<'_, T> {
    /// Runs `job` on the desktop on a blocking thread, holding the lock only for it.
    async fn with_desktop<R: Send + 'static>(
        &self,
        job: impl FnOnce(&mut NativeDesktop) -> Result<R, String> + Send + 'static,
    ) -> Result<Result<R, String>, ToolError> {
        let shared = Arc::clone(&self.shared);
        let desktop = self.desktop;
        self.call
            .run(self.signal, self.warn, move || {
                let mut guard = lock(&shared);
                // The call may have been aborted while it waited for the lock.
                interrupt::check()?;
                job(desktop(&mut *guard))
            })
            .await
    }
}

/// Runs a `computer_actions` call on the desktop inside `shared` (`desktop` picks it out).
///
/// The lock is held for one step at a time and never while a `wait` sleeps, so `/computer stop`,
/// `off` and `status` and session shutdown are not held up by a batch. The call, and the step it is
/// running, end when `signal` is aborted or `calls` aborts it; from the second step on it also ends
/// when computer use was turned off or the user latched a stop. `warn` hears of a step that may go
/// on after the call.
pub async fn run_cua<T: Send + 'static>(
    shared: Arc<Mutex<T>>,
    desktop: fn(&mut T) -> &mut NativeDesktop,
    params: Value,
    signal: AbortSignal,
    calls: &Calls,
    warn: &Warn,
) -> Result<ToolResult, ToolError> {
    if let Err(message) = validate_cua(&params, false) {
        return Ok(cua_error(INVALID_ARGUMENTS, &message, None));
    }
    let batch = params.get("action").and_then(Value::as_str) == Some("batch");
    let steps: Vec<Value> = if batch {
        params
            .get("actions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    } else {
        vec![params.clone()]
    };
    let failed = |index: usize, message: String| {
        let index = batch.then_some(index);
        let message = match index {
            Some(index) => format!("action {index} failed: {message}"),
            None => message,
        };
        cua_error("COMPUTER_ACTION_FAILED", &message, index)
    };
    let call = CuaCall {
        shared,
        desktop,
        call: calls.begin(),
        signal: &signal,
        warn,
    };
    let mut texts = Vec::new();
    let mut image = None;
    for (index, step) in steps.iter().enumerate() {
        signal.check()?;
        let wait = step.get("action").and_then(Value::as_str) == Some("wait");
        let first = step.clone();
        let started = call
            .with_desktop(move |native| {
                if index > 0 {
                    native.cua_gate()?;
                }
                if wait {
                    Ok(None)
                } else {
                    native.cua_step(&first).map(Some)
                }
            })
            .await?;
        let outcome = match started {
            Ok(Some(output)) => Ok(output),
            Ok(None) => {
                let ms = step.get("ms").and_then(Value::as_u64).unwrap_or(0);
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_millis(ms)) => {}
                    () = signal.cancelled() => return Err(ToolError::Aborted),
                }
                let waited = text_output(format!("Waited {ms} ms"));
                let step = step.clone();
                call.with_desktop(move |native| native.after_cua(&step, waited))
                    .await?
            }
            Err(message) => Err(message),
        };
        match outcome {
            Ok(output) => {
                texts.push(output.text);
                if output.image_png.is_some() {
                    image = output.image_png;
                }
            }
            Err(message) => return Ok(failed(index, message)),
        }
    }
    if batch && params.get("include_screenshot").and_then(Value::as_bool) == Some(true) {
        signal.check()?;
        let shot = call
            .with_desktop(|native| native.run("screenshot", &json!({})))
            .await?;
        match shot {
            Ok(output) => {
                texts.push(output.text);
                image = output.image_png;
            }
            Err(message) => return Ok(cua_error("COMPUTER_ACTION_FAILED", &message, None)),
        }
    }
    Ok(Output {
        text: texts.join("\n"),
        image_png: image,
        details: json!({"actions": steps.len()}),
    }
    .into_result())
}

fn is_suspended(status: &Value) -> bool {
    status.get("suspended").and_then(Value::as_bool) == Some(true)
}

fn optional_reason(status: &Value) -> Option<&str> {
    status
        .get("reason")
        .and_then(Value::as_str)
        .filter(|reason| !reason.is_empty())
}

fn stop_reason(status: &Value) -> String {
    optional_reason(status)
        .unwrap_or("stopped by the user")
        .to_owned()
}

/// `engine.hello`, `session.open` and `stopPath.start` with the configured chord.
fn open_session(
    engine: &mut EngineClient,
    settings: &ComputerSettings,
    artifact_dir: &Path,
    session_dir: Option<&Path>,
) -> Result<(), EngineError> {
    engine.call("engine.hello", json!({}), REQUEST_TIMEOUT)?;
    let opened = engine.call(
        "session.open",
        session_open_params(settings, artifact_dir, session_dir),
        REQUEST_TIMEOUT,
    )?;
    opened
        .get("resumeToken")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .clone_into(&mut engine.resume_token);
    engine.capabilities = opened.get("capabilities").cloned().unwrap_or(Value::Null);
    let status = engine.call(
        "stopPath.start",
        json!({"chord": settings.stop_hotkey}),
        REQUEST_TIMEOUT,
    )?;
    engine.set_stop(status);
    engine.start_heartbeat();
    Ok(())
}

fn text_output(text: impl Into<String>) -> Output {
    Output {
        text: text.into(),
        image_png: None,
        details: Value::Null,
    }
}

fn json_output(label: &str, value: Value) -> Output {
    let rendered = serde_json::to_string_pretty(&value).unwrap_or_default();
    Output {
        text: format!("{label}:\n{}", clip(&rendered, 30_000)),
        image_png: None,
        details: value,
    }
}

fn require_point(params: &Value) -> Result<(f64, f64), EngineError> {
    match (number_param(params, "x"), number_param(params, "y")) {
        (Some(x), Some(y)) => Ok((x, y)),
        _ => Err(EngineError::message("this action needs `x` and `y`")),
    }
}

fn require_str(params: &Value, key: &str, action: &str) -> Result<String, EngineError> {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| EngineError::message(format!("`{action}` needs `{key}`")))
}

/// Pointer request parameters in the coordinate frame of the target's latest screenshot.
fn pointer_params(
    target: &str,
    frames: &HashMap<String, String>,
    mut fields: Map<String, Value>,
) -> Value {
    fields.insert("target".into(), json!(target));
    if let Some(frame) = frames.get(target) {
        fields.insert("frameId".into(), json!(frame));
    }
    Value::Object(fields)
}

/// The checked `delivery` parameter: whether input may bring its window to the front.
fn delivery_param(params: &Value) -> Result<Option<&str>, EngineError> {
    match params.get("delivery") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(mode)) if matches!(mode.as_str(), "background" | "foreground") => {
            Ok(Some(mode))
        }
        Some(other) => Err(EngineError::message(format!(
            "`delivery` must be \"background\" or \"foreground\", not {other}"
        ))),
    }
}

/// Request options that hold only the delivery mode.
fn delivery_opts(delivery: Option<&str>) -> Value {
    delivery.map_or_else(|| json!({}), |mode| json!({"deliveryMode": mode}))
}

fn pointer_opts(params: &Value, count: Option<u64>, delivery: Option<&str>) -> Value {
    let mut opts = Map::new();
    if let Some(mode) = delivery {
        opts.insert("deliveryMode".into(), json!(mode));
    }
    if let Some(button) = str_param(params, "button") {
        opts.insert("button".into(), json!(button));
    }
    if let Some(count) = count {
        opts.insert("count".into(), json!(count));
    }
    let modifiers = string_list(params, "modifiers");
    if !modifiers.is_empty() {
        opts.insert("modifiers".into(), json!(modifiers));
    }
    Value::Object(opts)
}

fn engine_action(
    engine: &mut EngineClient,
    frames: &mut HashMap<String, String>,
    action: &str,
    target: &str,
    params: &Value,
    timeout: Duration,
) -> Result<Output, EngineError> {
    let done = |text: String| -> Result<Output, EngineError> { Ok(text_output(text)) };
    let delivery = delivery_param(params)?;
    match action {
        "screenshot" => {
            let shot = engine.call("capture", json!({"target": target}), timeout)?;
            if let Some(frame) = shot.get("frameId").and_then(Value::as_str) {
                frames.insert(target.to_owned(), frame.to_owned());
            }
            let width = shot.get("width").and_then(Value::as_u64).unwrap_or(0);
            let height = shot.get("height").and_then(Value::as_u64).unwrap_or(0);
            let details = json!({
                "width": width,
                "height": height,
                "target": target,
                "backend": "native",
                "mode": shot.get("mode"),
                "artifactPath": shot.get("artifactPath"),
            });
            let note = shot
                .get("note")
                .and_then(Value::as_str)
                .map(|note| format!(" ({note})"))
                .unwrap_or_default();
            match shot.get("data").and_then(Value::as_str) {
                Some(data) => {
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(data)
                        .map_err(|error| {
                            EngineError::message(format!("bad screenshot data: {error}"))
                        })?;
                    Ok(Output {
                        text: format!("Screenshot {width}x{height} of {target} (native){note}"),
                        image_png: Some(bytes),
                        details,
                    })
                }
                None => Ok(Output {
                    text: format!(
                        "Screenshot {width}x{height} of {target} was too large to return inline; saved to {}{note}",
                        shot.get("artifactPath")
                            .and_then(Value::as_str)
                            .unwrap_or("(no path)")
                    ),
                    image_png: None,
                    details,
                }),
            }
        }
        "click" | "double_click" => {
            let (x, y) = require_point(params)?;
            let count = if action == "double_click" {
                2
            } else {
                params
                    .get("clicks")
                    .and_then(Value::as_u64)
                    .unwrap_or(1)
                    .clamp(1, 3)
            };
            let mut fields = Map::new();
            fields.insert("x".into(), json!(x));
            fields.insert("y".into(), json!(y));
            fields.insert("opts".into(), pointer_opts(params, Some(count), delivery));
            engine.call("click", pointer_params(target, frames, fields), timeout)?;
            done(format!(
                "Clicked x{count} at ({x:.0}, {y:.0}) on {target} (native)"
            ))
        }
        "move" => {
            let (x, y) = require_point(params)?;
            let mut fields = Map::new();
            fields.insert("x".into(), json!(x));
            fields.insert("y".into(), json!(y));
            fields.insert("opts".into(), delivery_opts(delivery));
            engine.call("moveMouse", pointer_params(target, frames, fields), timeout)?;
            done(format!("Moved to ({x:.0}, {y:.0}) on {target} (native)"))
        }
        "drag" => {
            let path: Vec<Value> = params
                .get("path")
                .and_then(Value::as_array)
                .map(|points| {
                    points
                        .iter()
                        .filter_map(|point| {
                            let (x, y) = require_point(point).ok()?;
                            Some(json!({"x": x, "y": y}))
                        })
                        .collect()
                })
                .unwrap_or_default();
            if path.len() < 2 {
                return Err(EngineError::message(
                    "`drag` needs a `path` of at least two points",
                ));
            }
            let points = path.len();
            let mut fields = Map::new();
            fields.insert("path".into(), Value::Array(path));
            fields.insert("opts".into(), pointer_opts(params, None, delivery));
            engine.call("drag", pointer_params(target, frames, fields), timeout)?;
            done(format!(
                "Dragged through {points} points on {target} (native)"
            ))
        }
        "scroll" => {
            let (x, y) = require_point(params)?;
            let dx = number_param(params, "dx").unwrap_or(0.0);
            let dy = number_param(params, "dy").unwrap_or(0.0);
            let mut fields = Map::new();
            fields.insert("x".into(), json!(x));
            fields.insert("y".into(), json!(y));
            fields.insert("dx".into(), json!(dx));
            fields.insert("dy".into(), json!(dy));
            fields.insert("opts".into(), delivery_opts(delivery));
            engine.call("scroll", pointer_params(target, frames, fields), timeout)?;
            done(format!(
                "Scrolled ({dx:.0}, {dy:.0}) at ({x:.0}, {y:.0}) on {target} (native)"
            ))
        }
        "type" => {
            let text = require_str(params, "text", action)?;
            engine.call(
                "typeText",
                json!({"target": target, "text": text, "opts": delivery_opts(delivery)}),
                timeout,
            )?;
            done(format!(
                "Typed {} chars on {target} (native)",
                text.chars().count()
            ))
        }
        "key" => {
            // `computer_actions` passes one chord as a key list; the `computer` tool passes
            // chords like `ctrl+s`.
            let chords: Vec<Vec<String>> = match params.get("chord_keys") {
                Some(keys) => vec![string_list(&json!({"keys": keys}), "keys")],
                None => string_list(params, "keys")
                    .iter()
                    .map(|chord| {
                        chord
                            .split('+')
                            .map(str::trim)
                            .filter(|key| !key.is_empty())
                            .map(str::to_owned)
                            .collect()
                    })
                    .collect(),
            };
            if chords.is_empty() || chords.iter().any(Vec::is_empty) {
                return Err(EngineError::message("`key` needs `keys`"));
            }
            for keys in &chords {
                engine.call(
                    "keyChord",
                    json!({"target": target, "keys": keys, "opts": delivery_opts(delivery)}),
                    timeout,
                )?;
            }
            let shown: Vec<String> = chords.iter().map(|keys| keys.join("+")).collect();
            done(format!("Pressed {} on {target} (native)", shown.join(", ")))
        }
        "windows" => {
            let windows = engine.call("windows", json!({}), timeout)?;
            let full = windows.as_array().map(Vec::len) == Some(WINDOW_LIST_LIMIT);
            let mut output = json_output("Windows", windows);
            if full {
                output.text.push_str(&format!(
                    "\n(only the first {WINDOW_LIST_LIMIT} windows are listed)"
                ));
            }
            Ok(output)
        }
        "displays" => Ok(json_output(
            "Displays",
            engine.call("displays", json!({}), timeout)?,
        )),
        "capabilities" => Ok(json_output(
            "Capabilities",
            engine.call("capabilities", json!({}), timeout)?,
        )),
        "status" => {
            let status = engine.call("stopPath.status", json!({}), timeout)?;
            engine.set_stop(status.clone());
            Ok(json_output("Stop path", status))
        }
        "ax_snapshot" => {
            let mut request = json!({"target": target});
            if let Some(depth) = params.get("max_depth").and_then(Value::as_u64) {
                request["opts"] = json!({"maxDepth": depth});
            }
            Ok(json_output(
                "Accessibility tree",
                engine.call("ax.snapshot", request, timeout)?,
            ))
        }
        "ax_query" => {
            let query = match params.get("query") {
                Some(Value::String(title)) => json!({"title": title}),
                Some(query @ Value::Object(_)) => query.clone(),
                _ => {
                    return Err(EngineError::message(
                        "`ax_query` needs `query` ({role, title, value, limit})",
                    ));
                }
            };
            Ok(json_output(
                "Matching elements",
                engine.call(
                    "ax.query",
                    json!({"target": target, "query": query}),
                    timeout,
                )?,
            ))
        }
        "ax_element_at" => {
            let (x, y) = require_point(params)?;
            let mut fields = Map::new();
            fields.insert("x".into(), json!(x));
            fields.insert("y".into(), json!(y));
            Ok(json_output(
                "Element",
                engine.call(
                    "ax.elementAt",
                    pointer_params(target, frames, fields),
                    timeout,
                )?,
            ))
        }
        "clipboard_read" => {
            let clipboard = engine.call("clipboard.read", json!({}), timeout)?;
            let text = clipboard
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            Ok(Output {
                text: format!(
                    "Clipboard ({} chars):\n{}",
                    text.chars().count(),
                    clip(&text, 30_000)
                ),
                image_png: None,
                details: json!({"length": text.chars().count()}),
            })
        }
        "clipboard_write" => {
            let text = params
                .get("value")
                .or_else(|| params.get("text"))
                .and_then(Value::as_str)
                .ok_or_else(|| EngineError::message("`clipboard_write` needs `value` (or `text`)"))?
                .to_owned();
            engine.call("clipboard.write", json!({"text": text}), timeout)?;
            // X11 and Wayland drop a selection with the process that owns it.
            let lifetime = if cfg!(target_os = "linux") {
                "; it is available until computer use is turned off"
            } else {
                ""
            };
            done(format!(
                "Wrote {} chars to the clipboard{lifetime}",
                text.chars().count()
            ))
        }
        "raise_window" => {
            let window = require_str(params, "window", action)?;
            engine.call("raiseWindow", json!({"windowId": window}), timeout)?;
            done(format!("Raised window {window}"))
        }
        "ax_click" => {
            let reference = require_str(params, "ref", action)?;
            engine.call(
                "ax.click",
                json!({"ref": reference, "opts": delivery_opts(delivery)}),
                timeout,
            )?;
            done(format!("Clicked element {reference}"))
        }
        "ax_set_value" => {
            let reference = require_str(params, "ref", action)?;
            let value = require_str(params, "value", action)?;
            engine.call(
                "ax.setValue",
                json!({"ref": reference, "value": value}),
                timeout,
            )?;
            done(format!("Set the value of element {reference}"))
        }
        other => Err(EngineError::message(format!(
            "unknown native computer action {other:?}: use screenshot, click, double_click, move, drag, scroll, type, key, windows, displays, capabilities, status, ax_snapshot, ax_query, ax_element_at, clipboard_read, clipboard_write, raise_window, ax_click, ax_set_value or close"
        ))),
    }
}

/// The `computer` tool's permission requests: tiers apply to the `native` and `desktop` backends.
///
/// Without a `backend` the call can reach the desktop daemon while computer use is off. Whether a
/// browser tab takes it instead is not known here, so it is asked for as a desktop action.
pub fn computer_permission(params: &Value, native_on: bool) -> Vec<ToolPermissionRequest> {
    let Some(action) = params.get("action").and_then(Value::as_str) else {
        return tier("exec");
    };
    let read_actions = match params.get("backend") {
        Some(Value::String(backend)) if backend == "browser" => return Vec::new(),
        Some(Value::String(backend)) if backend == "native" => READ_ACTIONS,
        Some(Value::String(backend)) if backend == "desktop" => DESKTOP_READ_ACTIONS,
        None if native_on => READ_ACTIONS,
        None => DESKTOP_READ_ACTIONS,
        Some(_) => &[],
    };
    tier(if read_actions.contains(&action) {
        "read"
    } else {
        "exec"
    })
}

/// The `computer_actions` tool's permission requests.
pub fn cua_permission(params: &Value) -> Vec<ToolPermissionRequest> {
    match params.get("action").and_then(Value::as_str) {
        Some("screenshot" | "wait") => tier("read"),
        _ => tier("exec"),
    }
}

fn tier(name: &str) -> Vec<ToolPermissionRequest> {
    vec![ToolPermissionRequest::new(
        "computer",
        vec![name.to_owned()],
        vec![name.to_owned()],
    )]
}

const CUA_COMMON: &[&str] = &["action", "timeout", "include_screenshot"];

struct CuaShape {
    allowed: &'static [&'static str],
    required: &'static [&'static str],
}

fn cua_shape(action: &str) -> Option<CuaShape> {
    fn shape(allowed: &'static [&'static str], required: &'static [&'static str]) -> CuaShape {
        CuaShape { allowed, required }
    }
    Some(match action {
        "screenshot" => shape(&[], &[]),
        "click" | "double_click" => shape(&["x", "y", "button"], &["x", "y"]),
        "move" => shape(&["x", "y"], &["x", "y"]),
        "drag" => shape(
            &["x", "y", "to_x", "to_y", "button"],
            &["x", "y", "to_x", "to_y"],
        ),
        "scroll" => shape(&["x", "y", "scroll_x", "scroll_y"], &["x", "y"]),
        "type" => shape(&["text"], &["text"]),
        "keypress" => shape(&["keys"], &["keys"]),
        "wait" => shape(&["ms"], &["ms"]),
        "batch" => shape(&["actions"], &["actions"]),
        _ => return None,
    })
}

/// Checks one `computer_actions` call (and every batch entry) before any input.
pub fn validate_cua(params: &Value, nested: bool) -> Result<(), String> {
    let Some(object) = params.as_object() else {
        return Err("each action must be an object".into());
    };
    let action = object
        .get("action")
        .and_then(Value::as_str)
        .ok_or("`action` is required")?;
    if nested && action == "batch" {
        return Err("a batch cannot contain another batch".into());
    }
    let CuaShape { allowed, required } = cua_shape(action).ok_or_else(|| {
        format!("unknown action {action:?}: use screenshot, click, double_click, move, drag, scroll, type, keypress, wait or batch")
    })?;
    for key in object.keys() {
        if !CUA_COMMON.contains(&key.as_str()) && !allowed.contains(&key.as_str()) {
            return Err(format!("`{key}` is not used by `{action}`"));
        }
    }
    for key in required {
        if !object.contains_key(*key) {
            return Err(format!("`{action}` needs `{key}`"));
        }
    }
    for (key, value) in object {
        let ok = match key.as_str() {
            "action" => true,
            "x" | "y" | "to_x" | "to_y" | "scroll_x" | "scroll_y" => value.is_number(),
            "button" => matches!(value.as_str(), Some("left" | "right" | "middle")),
            "text" => value.is_string(),
            "keys" => value.as_array().is_some_and(|keys| {
                !keys.is_empty()
                    && keys
                        .iter()
                        .all(|key| key.as_str().is_some_and(|key| !key.trim().is_empty()))
            }),
            "ms" => value.is_u64(),
            "timeout" => value.as_f64().is_some_and(|seconds| seconds > 0.0),
            "include_screenshot" => value.is_boolean(),
            "actions" => value.as_array().is_some_and(|actions| !actions.is_empty()),
            _ => false,
        };
        if !ok {
            return Err(format!("`{key}` has an invalid value for `{action}`"));
        }
    }
    if action == "scroll" && !object.contains_key("scroll_x") && !object.contains_key("scroll_y") {
        return Err("`scroll` needs `scroll_x` or `scroll_y`".into());
    }
    if object
        .get("ms")
        .and_then(Value::as_u64)
        .is_some_and(|ms| ms > MAX_WAIT_MS)
    {
        return Err(format!("`ms` is at most {MAX_WAIT_MS} per wait"));
    }
    if object
        .get("actions")
        .and_then(Value::as_array)
        .is_some_and(|actions| actions.len() > MAX_BATCH_STEPS)
    {
        return Err(format!("a batch holds at most {MAX_BATCH_STEPS} actions"));
    }
    if action == "batch"
        && let Some(actions) = object.get("actions").and_then(Value::as_array)
    {
        for (index, entry) in actions.iter().enumerate() {
            validate_cua(entry, true).map_err(|message| format!("actions[{index}]: {message}"))?;
        }
    }
    Ok(())
}

fn cua_error(code: &str, message: &str, failed_index: Option<usize>) -> ToolResult {
    let mut details = json!({"code": code, "message": message});
    if let Some(index) = failed_index {
        details["failedIndex"] = json!(index);
    }
    ToolResult {
        content: vec![ToolContent::text(format!("{code}: {message}"))],
        details: Some(details),
        structured_content: None,
        is_error: Some(true),
    }
}

#[cfg(test)]
#[path = "native_desktop_tests.rs"]
pub(crate) mod tests;
