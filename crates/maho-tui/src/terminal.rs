//! Port of senpi \`packages/tui/src/terminal.ts\`.
//!
//! Node's event loop is replaced by an explicit driver: input arrives through
//! [\`ProcessTerminal::feed\`] (or [\`ProcessTerminal::pump\`], which reads stdin), and every
//! senpi \`setTimeout\`/\`setInterval\` is a deadline on the injected [\`Clock\`] that
//! [\`ProcessTerminal::run_due_timers\`] fires in due order. Raw mode and io go through
//! [\`TerminalIo\`] (crossterm raw mode + rustix polling for the process terminal).

use std::cell::RefCell;
use std::collections::HashSet;
use std::io::Write;
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use regex::Regex;

use crate::keys::set_kitty_protocol_active;
use crate::mux::is_multiplexer_session_in;
use crate::native_modifiers::{ModifierKey, is_native_modifier_pressed};
use crate::native_platform::{NativePlatformHelper, get_native_platform_helper, node_platform};
use crate::process_env::{self, Env};
use crate::process_stdio::{self, StreamWrite};
use crate::stderr_observer::observe_process_stderr_writes;
use crate::stdin_buffer::{
    Clock, StdinBuffer, StdinBufferOptions, StdinEvent, StdinInput, SystemClock,
};
use crate::tmux_cursor_query::{
    TmuxCursorQuery, TmuxExecFile, finish_tmux_cursor_query, query_tmux_cursor_position,
};
use crate::tui::{DISABLE_TERMINAL_COLOR_SCHEME_NOTIFICATIONS, FRAME_END};
use crate::tui_alt_screen::{DISABLE_MOUSE, ENTER_ALT_SCREEN, EXIT_ALT_SCREEN};
use crate::wsl_session::is_wsl_session;

const TERMINAL_PROGRESS_KEEPALIVE_MS: u64 = 1000;
const TERMINAL_PROGRESS_ACTIVE_SEQUENCE: &str = "\x1b]9;4;3\x07";
const TERMINAL_PROGRESS_CLEAR_SEQUENCE: &str = "\x1b]9;4;0\x07";
/// What [`ENTER_ALT_SCREEN`] and [`EXIT_ALT_SCREEN`] have in common.
const ALT_SCREEN_SWITCH: &str = "\x1b[?1049";
/// Whether this process shows the alternate screen, for [`reset_abandoned_terminal`].
static ALT_SCREEN_OPEN: AtomicBool = AtomicBool::new(false);
const NATIVE_SHIFT_ENTER_SEQUENCE: &str = "\x1b[13;2u";
const DESIRED_KITTY_KEYBOARD_PROTOCOL_FLAGS: u32 = 7;
const DEAD_TERMINAL_ERROR_CODES: [&str; 4] = ["EIO", "EPIPE", "ENOTCONN", "ENXIO"];
const TERMINAL_HANGUP_CODE: &str = "EHUP";
/// Bun's macOS tty shim can report synchronous ioctl EIO as raw positive errno 5.
const EIO_ERRNO: i32 = 5;
/// Stable across darwin and linux; ENOTCONN is excluded because its number differs.
const EPIPE_ERRNO: i32 = 32;
const KEYBOARD_PROTOCOL_RESPONSE_FRAGMENT_TIMEOUT_MS: u64 = 150;
const CURSOR_QUERY_TIMEOUT_MS: u64 = 750;
const STDIN_ERROR_HANDLER_GRACE_MS: u64 = 250;
const DEFAULT_ESCAPE_TIMEOUT_MS: f64 = 50.0;
const DEFAULT_REMOTE_ESCAPE_TIMEOUT_MS: f64 = 100.0;
const DEFAULT_BURST_WINDOW_MS: f64 = 20.0;
const DEFAULT_SSH_BURST_WINDOW_MS: f64 = 100.0;

static KITTY_KEYBOARD_PROTOCOL_QUERY: LazyLock<String> =
    LazyLock::new(|| format!("\x1b[>{DESIRED_KITTY_KEYBOARD_PROTOCOL_FLAGS}u\x1b[?u\x1b[c"));
static ERRNO_IN_MESSAGE_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"errno:\s*(\d+)").expect("valid regex"));
static CURSOR_POSITION_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\x1b\[\?(\d+);(\d+)(?:;(\d+))?R$").expect("valid regex"));
static KITTY_FLAGS_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\x1b\[\?(\d+)u$").expect("valid regex"));
static DEVICE_ATTRIBUTES_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\x1b\[\?[\d;]*c$").expect("valid regex"));
static PRIVATE_PREFIX_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\x1b\[\?[\d;]*$").expect("valid regex"));
static FINAL_BYTE_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\x40-\x7e]").expect("valid regex"));
static WSL_INTEROP_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/run/WSL/\d+_interop$").expect("valid regex"));
static TITLE_CONTROL_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\x{0000}-\x{001f}\x{007f}-\x{009f}]").expect("valid regex"));
static JS_DECIMAL_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[+-]?(?:\d+\.?\d*|\.\d+)(?:[eE][+-]?\d+)?$").expect("valid regex")
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorPosition {
    pub row: u64,
    pub column: u64,
    pub page: Option<u64>,
}

pub fn parse_cursor_position_response(sequence: &str) -> Option<CursorPosition> {
    let captures = CURSOR_POSITION_PATTERN.captures(sequence)?;
    let number = |i: usize| captures.get(i).and_then(|m| m.as_str().parse::<u64>().ok());
    Some(CursorPosition {
        row: number(1)?,
        column: number(2)?,
        page: match captures.get(3) {
            Some(_) => Some(number(3)?),
            None => None,
        },
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyboardProtocolNegotiationSequence {
    KittyFlags { flags: u64 },
    DeviceAttributes,
    CursorPosition(CursorPosition),
}

pub fn parse_keyboard_protocol_negotiation_sequence(
    sequence: &str,
) -> Option<KeyboardProtocolNegotiationSequence> {
    if let Some(position) = parse_cursor_position_response(sequence) {
        return Some(KeyboardProtocolNegotiationSequence::CursorPosition(
            position,
        ));
    }
    if let Some(captures) = KITTY_FLAGS_PATTERN.captures(sequence) {
        // \`Number.parseInt\` of an all-digit run; saturate instead of losing precision.
        let flags = captures[1].parse::<u64>().unwrap_or(u64::MAX);
        return Some(KeyboardProtocolNegotiationSequence::KittyFlags { flags });
    }
    DEVICE_ATTRIBUTES_PATTERN
        .is_match(sequence)
        .then_some(KeyboardProtocolNegotiationSequence::DeviceAttributes)
}

fn is_keyboard_protocol_negotiation_sequence_prefix(sequence: &str) -> bool {
    sequence == "\x1b[" || PRIVATE_PREFIX_PATTERN.is_match(sequence)
}

pub fn is_apple_terminal_session() -> bool {
    node_platform() == "darwin"
        && process_env::var("TERM_PROGRAM").as_deref() == Some("Apple_Terminal")
}

/// Refresh terminal dimensions on POSIX by sending SIGWINCH to this process. Best-effort:
/// restricted seccomp/LSM policies may reject \`kill(2)\` (EACCES); the refresh is then skipped.
pub fn refresh_terminal_dimensions() {
    refresh_terminal_dimensions_with(node_platform(), std::process::id(), send_sigwinch);
}

fn refresh_terminal_dimensions_with(
    platform: &str,
    pid: u32,
    kill: impl FnOnce(u32) -> std::io::Result<()>,
) {
    if platform == "win32" || pid == 0 {
        return;
    }
    // Signal delivery not permitted in this environment is ignored.
    let _ = kill(pid);
}

#[cfg(unix)]
fn send_sigwinch(pid: u32) -> std::io::Result<()> {
    let pid = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    rustix::process::kill_process(pid, rustix::process::Signal::WINCH).map_err(std::io::Error::from)
}

#[cfg(not(unix))]
fn send_sigwinch(_pid: u32) -> std::io::Result<()> {
    Ok(())
}

pub fn normalize_native_shift_enter_input(
    data: &str,
    should_detect_native_shift_enter: bool,
    is_shift_pressed: bool,
) -> String {
    if should_detect_native_shift_enter && data == "\r" && is_shift_pressed {
        return NATIVE_SHIFT_ENTER_SEQUENCE.to_string();
    }
    data.to_string()
}

pub fn normalize_apple_terminal_input(
    data: &str,
    is_apple_terminal: bool,
    is_shift_pressed: bool,
) -> String {
    normalize_native_shift_enter_input(data, is_apple_terminal, is_shift_pressed)
}

fn js_trimmed<'a>(env: &'a Env, name: &str) -> Option<&'a str> {
    env.get(name).map(|v| v.trim())
}

fn default_socket_exists(socket_path: &str) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        std::fs::metadata(socket_path).is_ok_and(|m| m.file_type().is_socket())
    }
    #[cfg(not(unix))]
    {
        let _ = socket_path;
        false
    }
}

/// \`normalizeWarpWslShiftEnterInput(data, env, platform, socketExists)\`.
pub fn normalize_warp_wsl_shift_enter_input(
    data: &str,
    env: &Env,
    platform: &str,
    socket_exists: Option<&dyn Fn(&str) -> bool>,
) -> String {
    if data != "\n" || platform != "linux" {
        return data.to_string();
    }
    let non_empty = |name: &str| js_trimmed(env, name).is_some_and(|v| !v.is_empty());
    if is_multiplexer_session_in(env)
        || non_empty("SSH_CONNECTION")
        || non_empty("SSH_CLIENT")
        || non_empty("SSH_TTY")
    {
        return data.to_string();
    }
    let is_warp = non_empty("WARP_SESSION_ID") || non_empty("WARP_TERMINAL_SESSION_UUID");
    let is_wsl = is_warp
        && js_trimmed(env, "WSL_INTEROP").is_some_and(|interop| {
            WSL_INTEROP_PATTERN.is_match(interop)
                && match socket_exists {
                    Some(check) => check(interop),
                    None => default_socket_exists(interop),
                }
        });
    if is_warp && is_wsl {
        NATIVE_SHIFT_ENTER_SEQUENCE.to_string()
    } else {
        data.to_string()
    }
}

pub fn keyboard_enhancement_enabled() -> bool {
    match process_env::var("PI_TUI_KEYBOARD_PROTOCOL") {
        None => true,
        Some(value) => !["0", "false", "no", "off"].contains(&value.to_lowercase().as_str()),
    }
}

/// JS \`Number(value)\` for environment strings.
fn js_number(value: &str) -> f64 {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return 0.0;
    }
    let radix = |prefix: &str, radix: u32| {
        trimmed
            .strip_prefix(prefix)
            .or_else(|| trimmed.strip_prefix(&prefix.to_uppercase()))
            .map(|digits| {
                if digits.is_empty() {
                    return f64::NAN;
                }
                digits
                    .chars()
                    .try_fold(0f64, |acc, c| {
                        c.to_digit(radix)
                            .map(|d| acc * f64::from(radix) + f64::from(d))
                    })
                    .unwrap_or(f64::NAN)
            })
    };
    if let Some(n) = radix("0x", 16)
        .or_else(|| radix("0o", 8))
        .or_else(|| radix("0b", 2))
    {
        return n;
    }
    match trimmed {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    if JS_DECIMAL_PATTERN.is_match(trimmed) {
        trimmed.parse::<f64>().unwrap_or(f64::NAN)
    } else {
        f64::NAN
    }
}

/// How long to wait for the rest of an escape sequence before dispatching a lone ESC.
/// Legacy Alt+key input is ESC plus another byte, so high-latency transports (SSH, the WSL
/// interop pipe) need a longer reassembly window. `platform` uses Node's names.
pub fn resolve_escape_timeout_ms(env: &Env, platform: &str) -> f64 {
    let configured = env
        .get("PI_TUI_ESC_TIMEOUT")
        .map_or(f64::NAN, |v| js_number(v));
    if configured.is_finite() && configured > 0.0 {
        return configured;
    }
    if process_env::truthy(env, "SSH_CONNECTION")
        || process_env::truthy(env, "SSH_TTY")
        || is_wsl_session(env, platform, Path::new("/proc/version"))
    {
        return DEFAULT_REMOTE_ESCAPE_TIMEOUT_MS;
    }
    DEFAULT_ESCAPE_TIMEOUT_MS
}

/// How long a line break that ends a read with text is held as a possible paste fragment
/// when the terminal sends no bracketed-paste markers. Paste chunks over SSH arrive further
/// apart, so the default window is longer there. `PI_TUI_BURST_WINDOW_MS=0` never holds a
/// line break.
pub fn resolve_burst_window_ms(env: &Env) -> f64 {
    if let Some(raw) = env.get("PI_TUI_BURST_WINDOW_MS").map(|v| v.trim())
        && !raw.is_empty()
    {
        let configured = js_number(raw);
        if configured.is_finite() && configured >= 0.0 {
            return configured;
        }
    }
    if process_env::truthy(env, "SSH_CONNECTION") || process_env::truthy(env, "SSH_TTY") {
        return DEFAULT_SSH_BURST_WINDOW_MS;
    }
    DEFAULT_BURST_WINDOW_MS
}

/// Node-style error carried by terminal io failures (\`code\`, \`errno\`, \`message\`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalError {
    pub code: Option<String>,
    pub errno: Option<i32>,
    pub message: String,
}

impl TerminalError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            code: None,
            errno: None,
            message: message.into(),
        }
    }

    #[must_use]
    pub fn with_code(mut self, code: &str) -> Self {
        self.code = Some(code.to_string());
        self
    }

    #[must_use]
    /// The controlling terminal is gone: stdin reached end-of-file (the PTY master closed).
    pub fn hangup() -> Self {
        Self::new("stdin reached end-of-file: the terminal hung up").with_code(TERMINAL_HANGUP_CODE)
    }

    /// Whether this error reports a hung-up terminal (see [`TerminalError::hangup`]).
    pub fn is_hangup(&self) -> bool {
        self.code.as_deref() == Some(TERMINAL_HANGUP_CODE)
    }

    pub fn with_errno(mut self, errno: i32) -> Self {
        self.errno = Some(errno);
        self
    }
}

impl std::fmt::Display for TerminalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TerminalError {}

impl From<std::io::Error> for TerminalError {
    fn from(error: std::io::Error) -> Self {
        let message = error.to_string();
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut out = Self::new(message);
        #[cfg(unix)]
        if let Some(errno) = rustix::io::Errno::from_io_error(&error) {
            use rustix::io::Errno;
            let code = match errno {
                Errno::IO => Some("EIO"),
                Errno::PIPE => Some("EPIPE"),
                Errno::NOTCONN => Some("ENOTCONN"),
                // `/dev/tty` with no controlling terminal left (the session's tty hung up).
                Errno::NXIO => Some("ENXIO"),
                Errno::BADF => Some("EBADF"),
                Errno::INVAL => Some("EINVAL"),
                _ => None,
            };
            out.code = code.map(str::to_string);
            out.errno = Some(-errno.raw_os_error());
        }
        out
    }
}

fn is_dead_terminal_error(error: &TerminalError) -> bool {
    if let Some(code) = &error.code {
        return DEAD_TERMINAL_ERROR_CODES.contains(&code.as_str());
    }
    if error.errno == Some(EIO_ERRNO) {
        return true;
    }
    ERRNO_IN_MESSAGE_PATTERN
        .captures(&error.message)
        .and_then(|c| c[1].parse::<i32>().ok())
        .is_some_and(|errno| errno == EIO_ERRNO || errno == EPIPE_ERRNO)
}

/// A vanished or re-backgrounded controlling terminal fails the next stdin read with EIO;
/// that is the only stdin error this module owns (Node code "EIO"/errno -5, Bun errno 5).
fn is_terminal_detach_stdin_error(error: &TerminalError) -> bool {
    error.code.as_deref() == Some("EIO")
        || error.errno == Some(EIO_ERRNO)
        || error.errno == Some(-EIO_ERRNO)
}

thread_local! {
    static STDIN_ERROR_SUBSCRIBERS: RefCell<HashSet<u64>> = RefCell::new(HashSet::new());
    static NEXT_SUBSCRIBER_ID: RefCell<u64> = const { RefCell::new(0) };
}

pub fn stdin_error_subscriber_count_for_tests() -> usize {
    STDIN_ERROR_SUBSCRIBERS.with(|s| s.borrow().len())
}

pub fn stdin_error_dispatcher_installed_for_tests() -> bool {
    stdin_error_subscriber_count_for_tests() > 0
}

/// The stdin "error" dispatch: detach errors are swallowed while a terminal subscribes; every
/// other error (and any error with no subscriber) propagates like an unlistened EventEmitter error.
pub fn dispatch_stdin_error(error: TerminalError) -> Result<(), TerminalError> {
    let subscribed = stdin_error_dispatcher_installed_for_tests();
    if !subscribed || !is_terminal_detach_stdin_error(&error) {
        return Err(error);
    }
    Ok(())
}

fn subscribe_to_stdin_errors() -> u64 {
    let id = NEXT_SUBSCRIBER_ID.with(|n| {
        let mut n = n.borrow_mut();
        *n += 1;
        *n
    });
    STDIN_ERROR_SUBSCRIBERS.with(|s| s.borrow_mut().insert(id));
    id
}

fn unsubscribe_from_stdin_errors(id: u64) {
    STDIN_ERROR_SUBSCRIBERS.with(|s| s.borrow_mut().remove(&id));
}

/// Raw terminal io behind [\`ProcessTerminal\`].
pub trait TerminalIo {
    fn write(&mut self, data: &str);
    fn is_raw(&self) -> bool;
    fn set_raw_mode(&mut self, raw: bool) -> Result<(), TerminalError>;
    fn resume(&mut self) {}
    fn pause(&mut self) {}
    /// \`(columns, rows)\` when the output is a tty.
    fn size(&self) -> Option<(u16, u16)>;
    /// Waits up to \`timeout_ms\` for stdin bytes; \`Ok(None)\` on timeout.
    fn read_input(&mut self, timeout_ms: u64) -> Result<Option<Vec<u8>>, TerminalError>;
    fn refresh_dimensions(&mut self) {
        refresh_terminal_dimensions();
    }
}

/// The process's stdin/stdout: crossterm raw mode, rustix poll/read, stdout via [\`process_stdio\`].
#[derive(Debug, Default)]
#[cfg(not(windows))]
pub struct ProcessIo;

#[cfg(windows)]
#[derive(Debug, Default)]
pub struct ProcessIo {
    pending_high_surrogate: Option<u16>,
}

impl TerminalIo for ProcessIo {
    fn write(&mut self, data: &str) {
        process_stdio::stdout_write(data);
    }

    fn is_raw(&self) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        {
            crossterm::terminal::is_raw_mode_enabled().unwrap_or(false)
        }
        #[cfg(target_arch = "wasm32")]
        {
            false
        }
    }

    fn set_raw_mode(&mut self, raw: bool) -> Result<(), TerminalError> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let result = if raw {
                crossterm::terminal::enable_raw_mode()
            } else {
                crossterm::terminal::disable_raw_mode()
            };
            result.map_err(TerminalError::from)
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = raw;
            Ok(())
        }
    }

    fn size(&self) -> Option<(u16, u16)> {
        #[cfg(unix)]
        {
            // While fd 1 is redirected to the log, read the size from the saved terminal duplicate.
            if let Some(size) = crate::fd_redirect::redirected_terminal_size() {
                return Some(size);
            }
            let size = rustix::termios::tcgetwinsize(rustix::stdio::stdout()).ok()?;
            Some((size.ws_col, size.ws_row))
        }
        #[cfg(all(not(unix), not(target_arch = "wasm32")))]
        {
            crossterm::terminal::size().ok()
        }
        #[cfg(target_arch = "wasm32")]
        {
            None
        }
    }

    fn read_input(&mut self, timeout_ms: u64) -> Result<Option<Vec<u8>>, TerminalError> {
        #[cfg(unix)]
        {
            use rustix::event::{PollFd, PollFlags, Timespec, poll};
            let stdin = rustix::stdio::stdin();
            let mut fds = [PollFd::new(&stdin, PollFlags::IN)];
            let timeout = Timespec {
                tv_sec: i64::try_from(timeout_ms / 1000).unwrap_or(i64::MAX),
                tv_nsec: i64::try_from((timeout_ms % 1000) * 1_000_000).unwrap_or(0),
            };
            match poll(&mut fds, Some(&timeout)) {
                Ok(0) => return Ok(None),
                Ok(_) => {}
                Err(rustix::io::Errno::INTR) => return Ok(None),
                Err(e) => return Err(std::io::Error::from(e).into()),
            }
            let mut buf = vec![0u8; 4096];
            match rustix::io::read(stdin, &mut buf) {
                // poll reported stdin readable and the read returned nothing: end-of-file. A
                // terminal never ends on its own, so its PTY master closed; every later poll
                // returns at once, so reporting it as no input would spin the caller's loop.
                Ok(0) => Err(TerminalError::hangup()),
                Ok(n) => {
                    buf.truncate(n);
                    Ok(Some(buf))
                }
                Err(rustix::io::Errno::INTR | rustix::io::Errno::AGAIN) => Ok(None),
                Err(e) => Err(std::io::Error::from(e).into()),
            }
        }
        #[cfg(windows)]
        {
            read_console_input(timeout_ms, &mut self.pending_high_surrogate)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = timeout_ms;
            Ok(None)
        }
    }
}

/// Whether stdin has bytes (or a hangup) to read right now: a zero-timeout `poll(2)`.
#[cfg(unix)]
pub fn stdin_has_input() -> bool {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let stdin = rustix::stdio::stdin();
    let mut fds = [PollFd::new(&stdin, PollFlags::IN)];
    let now = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    poll(&mut fds, Some(&now)).is_ok_and(|ready| ready > 0)
}

/// Windows has no pollable stdin: wait on the console input buffer and turn its key events back
/// into the byte stream Node's raw-mode stdin delivers. With `ENABLE_VIRTUAL_TERMINAL_INPUT`
/// (set in `start`) special keys arrive as VT sequences, one key event per UTF-16 unit.
#[cfg(windows)]
fn read_console_input(
    timeout_ms: u64,
    pending_high_surrogate: &mut Option<u16>,
) -> Result<Option<Vec<u8>>, TerminalError> {
    use crossterm_winapi::{Console, Handle, HandleType, InputRecord};
    use std::time::{Duration, Instant};

    let console = Console::from(Handle::new(HandleType::InputHandle)?);
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if !wait_for_console_input(remaining)? {
            return Ok(None);
        }
        if console.number_of_console_input_events()? > 0 {
            let mut units = Vec::new();
            for record in console.read_console_input()? {
                if let InputRecord::KeyEvent(key) = record {
                    // crossterm_winapi hides the raw mask behind `has_state`; bits 0-8 are all of it.
                    let control_state: u32 = (0..9)
                        .map(|bit| 1u32 << bit)
                        .filter(|mask| key.control_key_state.has_state(*mask))
                        .sum();
                    let text = console_record_text(
                        key.virtual_key_code,
                        key.key_down,
                        key.u_char,
                        control_state,
                    );
                    units.extend(text.repeat(usize::from(key.repeat_count.max(1))));
                }
            }
            if let Some(bytes) = decode_console_units(units, pending_high_surrogate) {
                return Ok(Some(bytes));
            }
            // Only releases, focus, mouse, menu or resize records were queued: consumed, wait again.
        }
    }
}

/// Joins the UTF-16 units of one read into bytes. A high surrogate at the end waits in
/// `pending_high_surrogate` for its other half; `None` when nothing is complete yet.
#[cfg(any(windows, test))]
fn decode_console_units(
    mut units: Vec<u16>,
    pending_high_surrogate: &mut Option<u16>,
) -> Option<Vec<u8>> {
    if units.is_empty() {
        return None;
    }
    if let Some(high) = pending_high_surrogate.take() {
        units.insert(0, high);
    }
    if units.last().is_some_and(|u| (0xd800..=0xdbff).contains(u)) {
        *pending_high_surrogate = units.pop();
    }
    (!units.is_empty()).then(|| String::from_utf16_lossy(&units).into_bytes())
}

/// The `KEY_EVENT_RECORD` fields → the UTF-16 units Node's raw-mode stdin would have delivered.
///
/// Which records carry text is libuv's rule (`src/win/tty.c`): a key release counts only when it is
/// Alt's and carries a character, which is how the console reports an Alt code and some emoji input;
/// the numpad presses that compose such a code under the left Alt are not input themselves.
///
/// With `ENABLE_VIRTUAL_TERMINAL_INPUT` the console already expands special keys into VT
/// sequences, so `u_char` carries every byte. When the console rejects that mode (legacy conhost,
/// redirected handle) the same keys arrive with `u_char == 0` and only a virtual-key code, which
/// would otherwise be dropped; this maps those to the sequences the renderer expects.
#[cfg(any(windows, test))]
fn console_record_text(
    virtual_key: u16,
    key_down: bool,
    unit: u16,
    control_state: u32,
) -> Vec<u16> {
    const RIGHT_ALT_PRESSED: u32 = 0x0001;
    const LEFT_ALT_PRESSED: u32 = 0x0002;
    const CTRL_PRESSED: u32 = 0x0004 | 0x0008;
    const SHIFT_PRESSED: u32 = 0x0010;
    /// Set for the dedicated navigation keys, clear for the same keys on the numpad.
    const ENHANCED_KEY: u32 = 0x0100;
    const VK_MENU: u16 = 0x12;

    if !key_down && (virtual_key != VK_MENU || unit == 0) {
        return Vec::new();
    }
    // VK_CLEAR, VK_PRIOR..=VK_DOWN, VK_INSERT and VK_NUMPAD0..=VK_NUMPAD9.
    if control_state & LEFT_ALT_PRESSED != 0
        && control_state & ENHANCED_KEY == 0
        && matches!(virtual_key, 0x0c | 0x21..=0x28 | 0x2d | 0x60..=0x69)
    {
        return Vec::new();
    }
    let shift = control_state & SHIFT_PRESSED != 0;
    let sequence: &[u16] = match virtual_key {
        // A shifted Tab is reported as a plain 0x09 tab even without VT input.
        0x09 if shift => &[0x1b, b'[' as u16, b'Z' as u16],
        0x09 => &[0x09],
        0x0d => &[0x0d],
        0x1b => &[0x1b],
        0x08 => &[0x7f],
        0x25 => &[0x1b, b'[' as u16, b'D' as u16],
        0x26 => &[0x1b, b'[' as u16, b'A' as u16],
        0x27 => &[0x1b, b'[' as u16, b'C' as u16],
        0x28 => &[0x1b, b'[' as u16, b'B' as u16],
        0x24 => &[0x1b, b'[' as u16, b'H' as u16],
        0x23 => &[0x1b, b'[' as u16, b'F' as u16],
        0x21 => &[0x1b, b'[' as u16, b'5' as u16, b'~' as u16],
        0x22 => &[0x1b, b'[' as u16, b'6' as u16, b'~' as u16],
        0x2d => &[0x1b, b'[' as u16, b'2' as u16, b'~' as u16],
        0x2e => &[0x1b, b'[' as u16, b'3' as u16, b'~' as u16],
        0x70 => &[0x1b, b'O' as u16, b'P' as u16],
        0x71 => &[0x1b, b'O' as u16, b'Q' as u16],
        0x72 => &[0x1b, b'O' as u16, b'R' as u16],
        0x73 => &[0x1b, b'O' as u16, b'S' as u16],
        0x74 => &[0x1b, b'[' as u16, b'1' as u16, b'5' as u16, b'~' as u16],
        0x75 => &[0x1b, b'[' as u16, b'1' as u16, b'7' as u16, b'~' as u16],
        0x76 => &[0x1b, b'[' as u16, b'1' as u16, b'8' as u16, b'~' as u16],
        0x77 => &[0x1b, b'[' as u16, b'1' as u16, b'9' as u16, b'~' as u16],
        0x78 => &[0x1b, b'[' as u16, b'2' as u16, b'0' as u16, b'~' as u16],
        0x79 => &[0x1b, b'[' as u16, b'2' as u16, b'1' as u16, b'~' as u16],
        0x7a => &[0x1b, b'[' as u16, b'2' as u16, b'3' as u16, b'~' as u16],
        0x7b => &[0x1b, b'[' as u16, b'2' as u16, b'4' as u16, b'~' as u16],
        _ if unit != 0 => &[unit],
        _ => &[],
    };
    if unit == 0 && matches!(virtual_key, 0x21..=0x28 | 0x2d..=0x2e) {
        let alt = control_state & (LEFT_ALT_PRESSED | RIGHT_ALT_PRESSED) != 0;
        let ctrl = control_state & CTRL_PRESSED != 0;
        let modifier = 1 + u16::from(shift) + 2 * u16::from(alt) + 4 * u16::from(ctrl);
        if modifier != 1 {
            let mut modified = sequence[..sequence.len() - 1].to_vec();
            if modified.len() == 2 {
                modified.push(b'1' as u16);
            }
            modified.extend([
                b';' as u16,
                b'0' as u16 + modifier,
                sequence[sequence.len() - 1],
            ]);
            return modified;
        }
    }
    sequence.to_vec()
}

/// Blocks until the console input buffer holds a record or `timeout` passes; `Ok(false)` on timeout.
#[cfg(windows)]
#[allow(unsafe_code)]
fn wait_for_console_input(timeout: std::time::Duration) -> Result<bool, TerminalError> {
    use windows_sys::Win32::Foundation::{INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_INPUT_HANDLE};
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

    // u32::MAX is INFINITE; every caller passes a bounded budget.
    let millis = u32::try_from(timeout.as_millis())
        .unwrap_or(u32::MAX - 1)
        .min(u32::MAX - 1);
    // SAFETY: GetStdHandle has no preconditions. The handle belongs to the process and is not
    // closed here.
    let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: `handle` is the process's console input handle, valid and waitable for the life of
    // the process; it is signaled while unread input records are queued.
    match unsafe { WaitForSingleObject(handle, millis) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        _ => Err(std::io::Error::last_os_error().into()),
    }
}

/// Reports console input without reading any, so that an async loop need not block on the console.
///
/// A thread waits on the handle. The handle stays signalled until the queued records are read, so the
/// thread reports once and waits again only after the next [`arm`](Self::arm). Mouse, focus and size
/// records count as input too: read them all, or the next wait ends at once.
#[cfg(windows)]
pub struct ConsoleInputWatch {
    handles: Arc<WatchHandles>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(windows)]
struct WatchHandles {
    input: std::os::windows::io::OwnedHandle,
    /// Stays set once the watch ends.
    cancel: std::os::windows::io::OwnedHandle,
    /// Reset by the wait it ends.
    arm: std::os::windows::io::OwnedHandle,
}

#[cfg(windows)]
impl ConsoleInputWatch {
    /// Fails when `input` cannot be waited on.
    pub fn start(
        input: std::os::windows::io::OwnedHandle,
        on_input: impl Fn() + Send + 'static,
    ) -> std::io::Result<Self> {
        use windows_sys::Win32::System::Threading::INFINITE;
        wait_for_any([&input], 0)?;
        let handles = Arc::new(WatchHandles {
            input,
            cancel: create_event(true)?,
            arm: create_event(false)?,
        });
        let watched = Arc::clone(&handles);
        let thread = std::thread::Builder::new()
            .name("console-input".into())
            .spawn(move || {
                let WatchHandles { input, cancel, arm } = &*watched;
                while let Ok(Some(1)) = wait_for_any([cancel, arm], INFINITE) {
                    match wait_for_any([cancel, input], INFINITE) {
                        Ok(Some(0)) => break,
                        // A failed wait counts as input: the read that follows gets the error.
                        _ => on_input(),
                    }
                }
            })?;
        Ok(Self {
            handles,
            thread: Some(thread),
        })
    }

    /// Whether there is something to read right now; an error counts, so that the read reports it.
    pub fn has_input(&self) -> bool {
        !matches!(wait_for_any([&self.handles.input], 0), Ok(None))
    }

    /// Asks for one report of the next input.
    pub fn arm(&self) -> std::io::Result<()> {
        set_event(&self.handles.arm)
    }
}

#[cfg(windows)]
impl Drop for ConsoleInputWatch {
    fn drop(&mut self) {
        // Without the event the thread would never end, and neither would the join.
        if set_event(&self.handles.cancel).is_ok()
            && let Some(thread) = self.thread.take()
        {
            // It can only have panicked in `on_input`, and the panic hook reported that.
            let _ = thread.join();
        }
    }
}

/// The index of the first signalled handle; `Ok(None)` when none is within `millis`.
#[cfg(windows)]
#[allow(unsafe_code)]
fn wait_for_any<const N: usize>(
    handles: [&std::os::windows::io::OwnedHandle; N],
    millis: u32,
) -> std::io::Result<Option<usize>> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::WaitForMultipleObjects;

    let raw = handles.map(|handle| handle.as_raw_handle());
    // SAFETY: `raw` holds N handles, and `handles` borrows their owners, so they stay open.
    match unsafe { WaitForMultipleObjects(N as u32, raw.as_ptr(), 0, millis) } {
        WAIT_TIMEOUT => Ok(None),
        WAIT_FAILED => Err(std::io::Error::last_os_error()),
        signalled => Ok(Some((signalled - WAIT_OBJECT_0) as usize)),
    }
}

/// An unnamed event that is not set.
#[cfg(windows)]
#[allow(unsafe_code)]
fn create_event(manual_reset: bool) -> std::io::Result<std::os::windows::io::OwnedHandle> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::Threading::CreateEventW;

    // SAFETY: both pointers may be null: default security, no name.
    let event = unsafe {
        CreateEventW(
            std::ptr::null(),
            i32::from(manual_reset),
            0,
            std::ptr::null(),
        )
    };
    if event.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the call above returned this handle, and nothing else owns it.
    Ok(unsafe { OwnedHandle::from_raw_handle(event) })
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn set_event(event: &std::os::windows::io::OwnedHandle) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Threading::SetEvent;

    // SAFETY: `event` is borrowed, so the handle stays open during the call.
    if unsafe { SetEvent(event.as_raw_handle()) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Resolution of a [\`ProcessTerminal::query_cursor_position\`] call.
#[derive(Clone, Default)]
pub struct CursorQueryTicket(Rc<RefCell<Option<Option<CursorPosition>>>>);

impl CursorQueryTicket {
    /// \`None\` while pending; \`Some(result)\` once settled.
    pub fn result(&self) -> Option<Option<CursorPosition>> {
        *self.0.borrow()
    }

    pub fn is_same(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    fn resolved(position: Option<CursorPosition>) -> Self {
        Self(Rc::new(RefCell::new(Some(position))))
    }

    fn settle(&self, position: Option<CursorPosition>) {
        *self.0.borrow_mut() = Some(position);
    }
}

pub type InputHandler = Box<dyn FnMut(&str)>;
pub type ResizeHandler = Box<dyn FnMut()>;
pub type ExternalWriteListener = Arc<dyn Fn() + Send + Sync>;
/// Returns \`Err\` to reproduce a throwing handler (the write then falls back to raw stdout).
pub type ExternalStdoutHandler = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;
pub type ObserveExternalStderrWrites =
    Arc<dyn Fn(ExternalWriteListener) -> Box<dyn FnOnce() + Send>>;

/// Minimal terminal interface for the TUI.
pub trait Terminal {
    fn start(&mut self, on_input: InputHandler, on_resize: ResizeHandler);
    fn stop(&mut self) -> Result<(), TerminalError>;
    /// Drain stdin before exiting so Kitty key release events do not leak to the parent shell.
    fn drain_input(&mut self, max_ms: u64, idle_ms: u64);
    /// Optional for virtual/custom terminals that cannot answer private DECXCPR.
    fn query_cursor_position(&mut self) -> Option<CursorQueryTicket> {
        None
    }
    /// Observe external writes without changing their output policy; returns the unsubscribe.
    fn observe_external_writes(
        &mut self,
        _listener: ExternalWriteListener,
    ) -> Option<Box<dyn FnOnce()>> {
        None
    }
    fn write(&mut self, data: &str);
    fn columns(&self) -> u16;
    fn rows(&self) -> u16;
    fn kitty_protocol_active(&self) -> bool;
    fn move_by(&mut self, lines: i64);
    fn hide_cursor(&mut self);
    fn show_cursor(&mut self);
    fn clear_line(&mut self);
    fn clear_from_cursor(&mut self);
    fn clear_screen(&mut self);
    fn set_title(&mut self, title: &str);
    fn set_progress(&mut self, active: bool);
    /// Earliest pending timer deadline on the terminal clock.
    fn next_timer_deadline(&self) -> Option<u64> {
        None
    }
    /// Fires every timer whose deadline has passed.
    fn run_due_timers(&mut self) {}
}

#[derive(Default)]
pub struct ProcessTerminalOptions {
    /// Injectable out-of-band tmux cursor source.
    pub tmux_exec_file: Option<TmuxExecFile>,
    /// When set, stdout writes not issued by this terminal are hidden while started and
    /// forwarded here instead (they would desynchronize differential rendering).
    pub on_external_stdout_write: Option<ExternalStdoutHandler>,
    /// Observe actual stderr delivery when a host redirects diagnostics.
    pub observe_external_stderr_writes: Option<ObserveExternalStderrWrites>,
    pub io: Option<Box<dyn TerminalIo>>,
    pub clock: Option<Arc<dyn Clock>>,
    /// Console modes to switch and put back; the registered Windows helper by default.
    pub native_platform: Option<Arc<dyn NativePlatformHelper>>,
}

struct PendingCursorQuery {
    ticket: CursorQueryTicket,
    timer_due: u64,
    issued: bool,
    tmux_pane: Option<String>,
    deadline: u64,
    tmux_second_read: Option<(u64, CursorPosition)>,
}

type Observers = Arc<Mutex<Vec<(u64, ExternalWriteListener)>>>;

fn note_external_write(observers: &Observers) {
    let listeners: Vec<ExternalWriteListener> = observers
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .map(|(_, l)| Arc::clone(l))
        .collect();
    for listener in listeners {
        listener();
    }
}

/// Hands the terminal back from another thread, for a process that ends while the thread that owns
/// its [`ProcessTerminal`] hangs. Does nothing while a program such as an editor has the terminal.
#[cfg(unix)]
pub fn reset_abandoned_terminal() {
    if !crossterm::terminal::is_raw_mode_enabled().unwrap_or(false) {
        return;
    }
    let screen = if ALT_SCREEN_OPEN.load(Ordering::SeqCst) {
        EXIT_ALT_SCREEN
    } else {
        "\r\n\x1b[J"
    };
    // The terminal itself: stdout and stderr are redirected while the UI runs. A terminal that is
    // gone needs no reset.
    if let Ok(mut terminal) = std::fs::OpenOptions::new().write(true).open("/dev/tty") {
        let _ = write!(
            terminal,
            "{DISABLE_MOUSE}{DISABLE_TERMINAL_COLOR_SCHEME_NOTIFICATIONS}{TERMINAL_PROGRESS_CLEAR_SEQUENCE}\x1b[?2004l\x1b[<u\x1b[>4;0m\x1b[0m{FRAME_END}{screen}\x1b[?25h"
        );
    }
    let _ = crossterm::terminal::disable_raw_mode();
}

/// Real terminal on the process stdin/stdout.
pub struct ProcessTerminal {
    io: Box<dyn TerminalIo>,
    clock: Arc<dyn Clock>,
    native_platform: Option<Arc<dyn NativePlatformHelper>>,
    /// Between `start` and `stop`: the terminal's modes are this object's to put back.
    started: bool,
    /// The renderer's last screen switch was into the alternate screen.
    alt_screen_open: bool,
    /// The console output mode and code page are switched, and they are not back yet.
    console_output_changed: bool,
    was_raw: bool,
    tmux_exec_file: Option<TmuxExecFile>,
    on_external_stdout_write: Option<ExternalStdoutHandler>,
    original_stdout_write: Option<StreamWrite>,
    guard_write: Option<StreamWrite>,
    raw_stdout_write: Option<StreamWrite>,
    observe_external_stderr_writes: ObserveExternalStderrWrites,
    stop_external_stderr_observation: Option<Box<dyn FnOnce() + Send>>,
    external_write_observers: Observers,
    next_observer_id: u64,
    keyboard_negotiation_settled: bool,
    cursor_query_timed_out: bool,
    cursor_query: Option<PendingCursorQuery>,
    forwarding_external_write: Arc<AtomicBool>,
    input_handler: Option<InputHandler>,
    resize_handler: Option<ResizeHandler>,
    kitty_protocol_active: bool,
    modify_other_keys_active: bool,
    keyboard_protocol_pushed: bool,
    pending_keyboard_protocol_device_attributes: u32,
    keyboard_protocol_negotiation_buffer: String,
    discarding_private_response: bool,
    keyboard_protocol_buffer_flush_due: Option<u64>,
    stdin_buffer: Option<StdinBuffer>,
    stdin_data_listening: bool,
    stdin_error_subscription: Option<u64>,
    stdin_error_cleanup_due: Option<u64>,
    progress_due: Option<u64>,
    last_size: Option<(u16, u16)>,
    write_log_path: String,
}

fn resolve_write_log_path() -> String {
    let env = process_env::var("PI_TUI_WRITE_LOG").unwrap_or_default();
    if env.is_empty() {
        return String::new();
    }
    if Path::new(&env).is_dir() {
        let ts = jiff::Zoned::now().strftime("%Y-%m-%d_%H-%M-%S").to_string();
        return Path::new(&env)
            .join(format!("tui-{ts}-{}.log", std::process::id()))
            .to_string_lossy()
            .into_owned();
    }
    env
}

impl Default for ProcessTerminal {
    fn default() -> Self {
        Self::new(ProcessTerminalOptions::default())
    }
}

impl ProcessTerminal {
    pub fn new(options: ProcessTerminalOptions) -> Self {
        let default_observe: ObserveExternalStderrWrites = Arc::new(observe_process_stderr_writes);
        Self {
            io: options.io.unwrap_or_else(|| Box::<ProcessIo>::default()),
            clock: options
                .clock
                .unwrap_or_else(|| Arc::new(SystemClock::default())),
            native_platform: options.native_platform,
            started: false,
            alt_screen_open: false,
            console_output_changed: false,
            was_raw: false,
            tmux_exec_file: options.tmux_exec_file,
            on_external_stdout_write: options.on_external_stdout_write,
            original_stdout_write: None,
            guard_write: None,
            raw_stdout_write: None,
            observe_external_stderr_writes: options
                .observe_external_stderr_writes
                .unwrap_or(default_observe),
            stop_external_stderr_observation: None,
            external_write_observers: Arc::new(Mutex::new(Vec::new())),
            next_observer_id: 0,
            keyboard_negotiation_settled: false,
            cursor_query_timed_out: false,
            cursor_query: None,
            forwarding_external_write: Arc::new(AtomicBool::new(false)),
            input_handler: None,
            resize_handler: None,
            kitty_protocol_active: false,
            modify_other_keys_active: false,
            keyboard_protocol_pushed: false,
            pending_keyboard_protocol_device_attributes: 0,
            keyboard_protocol_negotiation_buffer: String::new(),
            discarding_private_response: false,
            keyboard_protocol_buffer_flush_due: None,
            stdin_buffer: None,
            stdin_data_listening: false,
            stdin_error_subscription: None,
            stdin_error_cleanup_due: None,
            progress_due: None,
            last_size: None,
            write_log_path: resolve_write_log_path(),
        }
    }

    pub fn modify_other_keys_active(&self) -> bool {
        self.modify_other_keys_active
    }

    fn now(&self) -> u64 {
        self.clock.now_ms()
    }

    fn settle_cursor_query(&mut self, position: Option<CursorPosition>) {
        if let Some(pending) = self.cursor_query.take() {
            pending.ticket.settle(position);
        }
    }

    fn issue_cursor_query(&mut self) {
        let settled = self.keyboard_negotiation_settled;
        let Some(pending) = self.cursor_query.as_mut() else {
            return;
        };
        if !settled || pending.issued {
            return;
        }
        pending.issued = true;
        let pane = pending.tmux_pane.clone();
        let deadline = pending.deadline;
        self.raw_write("\x1b[?6n");
        let Some(pane) = pane else {
            return;
        };
        match query_tmux_cursor_position(
            &pane,
            deadline,
            self.tmux_exec_file.as_ref(),
            self.clock.as_ref(),
        ) {
            TmuxCursorQuery::Done(position) => self.finish_tmux_query(position),
            TmuxCursorQuery::SecondReadAt { due, first } => {
                if let Some(pending) = self.cursor_query.as_mut() {
                    pending.tmux_second_read = Some((due, first));
                }
            }
        }
    }

    fn finish_tmux_query(&mut self, position: Option<CursorPosition>) {
        let Some(deadline) = self.cursor_query.as_ref().map(|p| p.deadline) else {
            return;
        };
        if self.now() >= deadline {
            self.cursor_query_timed_out = true;
        }
        let result = if self.cursor_query_timed_out {
            None
        } else {
            position
        };
        self.settle_cursor_query(result);
    }

    fn raw_write(&mut self, data: &str) {
        if let Some(raw) = &self.raw_stdout_write {
            raw(data);
            return;
        }
        self.io.write(data);
    }

    fn install_external_stderr_observer(&mut self) {
        let empty = self
            .external_write_observers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty();
        if self.stop_external_stderr_observation.is_some() || empty {
            return;
        }
        let observers = Arc::clone(&self.external_write_observers);
        let listener: ExternalWriteListener = Arc::new(move || note_external_write(&observers));
        self.stop_external_stderr_observation =
            Some((self.observe_external_stderr_writes)(listener));
    }

    fn install_external_stdout_guard(&mut self) {
        let no_observers = self
            .external_write_observers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty();
        if (self.on_external_stdout_write.is_none() && no_observers)
            || self.original_stdout_write.is_some()
        {
            return;
        }
        let original = process_stdio::stdout_writer();
        let raw = Arc::clone(&original);
        self.original_stdout_write = Some(original);
        self.raw_stdout_write = Some(Arc::clone(&raw));
        let handler = self.on_external_stdout_write.clone();
        let observers = Arc::clone(&self.external_write_observers);
        let forwarding = Arc::clone(&self.forwarding_external_write);
        let guard: StreamWrite = Arc::new(move |text: &str| {
            let Some(handler) = handler
                .as_ref()
                .filter(|_| !forwarding.load(Ordering::SeqCst))
            else {
                note_external_write(&observers);
                raw(text);
                return;
            };
            forwarding.store(true, Ordering::SeqCst);
            if handler(text).is_err() {
                note_external_write(&observers);
                raw(text);
            }
            forwarding.store(false, Ordering::SeqCst);
        });
        self.guard_write = Some(Arc::clone(&guard));
        process_stdio::set_stdout_writer(guard);
    }

    fn remove_external_stdout_guard(&mut self) {
        let Some(original) = self.original_stdout_write.take() else {
            return;
        };
        process_stdio::set_stdout_writer(original);
        self.guard_write = None;
        self.raw_stdout_write = None;
    }

    /// Stdout writer installed while the guard is active (\`process.stdout.write\` identity).
    pub fn is_stdout_guard_installed(&self) -> bool {
        self.guard_write
            .as_ref()
            .is_some_and(|guard| Arc::ptr_eq(guard, &process_stdio::stdout_writer()))
    }

    fn setup_stdin_buffer(&mut self) {
        let env = process_env::current();
        let escape_timeout = resolve_escape_timeout_ms(&env, node_platform());
        let burst_window = resolve_burst_window_ms(&env);
        let options = StdinBufferOptions {
            timeout: None,
            // setTimeout truncates fractional delays.
            escape_timeout: Some(escape_timeout as u64),
            burst_window_ms: Some(burst_window as u64),
        };
        self.stdin_buffer = Some(StdinBuffer::with_clock(options, Arc::clone(&self.clock)));
    }

    pub(crate) fn query_and_enable_kitty_protocol(&mut self) {
        self.setup_stdin_buffer();
        self.stdin_data_listening = true;
        if !keyboard_enhancement_enabled() {
            return;
        }
        if process_env::var("TMUX").is_some() || process_env::var("TMUX_PANE").is_some() {
            self.enable_modify_other_keys();
        }
        self.keyboard_protocol_pushed = true;
        self.pending_keyboard_protocol_device_attributes += 1;
        self.clear_keyboard_protocol_negotiation_buffer();
        let query = KITTY_KEYBOARD_PROTOCOL_QUERY.clone();
        self.raw_write(&query);
    }

    #[cfg(test)]
    pub(crate) fn set_input_handler(&mut self, handler: InputHandler) {
        self.input_handler = Some(handler);
    }

    #[cfg(test)]
    pub(crate) fn set_was_raw(&mut self, was_raw: bool) {
        self.was_raw = was_raw;
    }

    /// Previous unconditional drain implementation, kept for before/after benchmarking in tests.
    #[cfg(test)]
    pub(crate) fn drain_input_unconditional_for_test(&mut self, max_ms: u64, idle_ms: u64) {
        self.disable_keyboard_protocols();
        let previous_handler = self.input_handler.take();
        let mut last_data_time = self.now();
        let end_time = self.now() + max_ms;
        loop {
            let now = self.now();
            if end_time <= now || now.saturating_sub(last_data_time) >= idle_ms {
                break;
            }
            match self.io.read_input(idle_ms.min(end_time - now)) {
                Ok(Some(bytes)) => {
                    last_data_time = self.now();
                    self.feed(bytes.as_slice());
                }
                Ok(None) => {}
                Err(_) => break,
            }
        }
        self.input_handler = previous_handler;
    }

    /// Feeds stdin data (the \`process.stdin\` "data" event).
    pub fn feed<'a>(&mut self, data: impl Into<StdinInput<'a>>) {
        if !self.stdin_data_listening {
            return;
        }
        let Some(buffer) = self.stdin_buffer.as_mut() else {
            return;
        };
        let events = buffer.process(data);
        self.handle_stdin_events(events);
    }

    fn handle_stdin_events(&mut self, events: Vec<StdinEvent>) {
        for event in events {
            match event {
                StdinEvent::Data(sequence) => self.handle_stdin_sequence(&sequence),
                StdinEvent::Paste(content) => {
                    if let Some(handler) = self.input_handler.as_mut() {
                        handler(&format!("\x1b[200~{content}\x1b[201~"));
                    }
                }
            }
        }
    }

    fn handle_stdin_sequence(&mut self, sequence: &str) {
        if self.discarding_private_response {
            if sequence.starts_with('\x1b') {
                self.discarding_private_response = false;
            } else {
                if FINAL_BYTE_PATTERN.is_match(sequence) {
                    self.discarding_private_response = false;
                }
                return;
            }
        }
        match self.read_keyboard_protocol_negotiation_sequence(sequence) {
            NegotiationRead::Pending => {
                // Wait briefly for the rest of a split Kitty response.
                self.schedule_keyboard_protocol_negotiation_buffer_flush();
            }
            NegotiationRead::Sequence(negotiation, full) => {
                if !self.handle_keyboard_protocol_negotiation_sequence(negotiation) {
                    self.forward_input_sequence(&full);
                }
            }
            NegotiationRead::None => self.forward_input_sequence(sequence),
        }
    }

    /// Returns false when the reply is not part of the keyboard negotiation (a DA1 that answers
    /// another query), so the caller forwards it as input.
    fn handle_keyboard_protocol_negotiation_sequence(
        &mut self,
        negotiation: KeyboardProtocolNegotiationSequence,
    ) -> bool {
        self.clear_keyboard_protocol_negotiation_buffer();
        match negotiation {
            KeyboardProtocolNegotiationSequence::CursorPosition(position) => {
                if self
                    .cursor_query
                    .as_ref()
                    .is_some_and(|q| q.issued && q.tmux_pane.is_none())
                {
                    self.settle_cursor_query(Some(position));
                }
                return true;
            }
            KeyboardProtocolNegotiationSequence::KittyFlags { flags } => {
                self.keyboard_negotiation_settled = true;
                self.issue_cursor_query();
                if flags != 0 {
                    self.disable_modify_other_keys();
                    if !self.kitty_protocol_active {
                        self.kitty_protocol_active = true;
                        set_kitty_protocol_active(true);
                    }
                } else {
                    self.enable_modify_other_keys();
                }
                return true;
            }
            KeyboardProtocolNegotiationSequence::DeviceAttributes => {
                if self.pending_keyboard_protocol_device_attributes == 0 {
                    return false;
                }
                self.pending_keyboard_protocol_device_attributes -= 1;
                self.keyboard_negotiation_settled = true;
                self.issue_cursor_query();
            }
        }
        if !self.kitty_protocol_active {
            self.enable_modify_other_keys();
        }
        true
    }

    fn read_keyboard_protocol_negotiation_sequence(&mut self, sequence: &str) -> NegotiationRead {
        if !self.keyboard_protocol_negotiation_buffer.is_empty() {
            let buffered = format!("{}{sequence}", self.keyboard_protocol_negotiation_buffer);
            if let Some(negotiation) = parse_keyboard_protocol_negotiation_sequence(&buffered) {
                self.clear_keyboard_protocol_negotiation_buffer();
                return NegotiationRead::Sequence(negotiation, buffered);
            }
            if is_keyboard_protocol_negotiation_sequence_prefix(&buffered) {
                self.set_keyboard_protocol_negotiation_buffer(buffered);
                return NegotiationRead::Pending;
            }
            self.flush_keyboard_protocol_negotiation_buffer_as_input(false);
        }
        if let Some(negotiation) = parse_keyboard_protocol_negotiation_sequence(sequence) {
            return NegotiationRead::Sequence(negotiation, sequence.to_string());
        }
        if is_keyboard_protocol_negotiation_sequence_prefix(sequence) {
            self.set_keyboard_protocol_negotiation_buffer(sequence.to_string());
            return NegotiationRead::Pending;
        }
        NegotiationRead::None
    }

    fn set_keyboard_protocol_negotiation_buffer(&mut self, sequence: String) {
        self.keyboard_protocol_buffer_flush_due = None;
        self.keyboard_protocol_negotiation_buffer = sequence;
    }

    fn clear_keyboard_protocol_negotiation_buffer(&mut self) {
        self.keyboard_protocol_buffer_flush_due = None;
        self.keyboard_protocol_negotiation_buffer.clear();
    }

    fn flush_keyboard_protocol_negotiation_buffer_as_input(&mut self, discard_tail: bool) {
        if self.keyboard_protocol_negotiation_buffer.is_empty() {
            return;
        }
        let sequence = std::mem::take(&mut self.keyboard_protocol_negotiation_buffer);
        self.clear_keyboard_protocol_negotiation_buffer();
        if PRIVATE_PREFIX_PATTERN.is_match(&sequence) {
            self.discarding_private_response = discard_tail;
            return;
        }
        self.forward_input_sequence(&sequence);
    }

    fn schedule_keyboard_protocol_negotiation_buffer_flush(&mut self) {
        if self.keyboard_protocol_negotiation_buffer.is_empty()
            || self.keyboard_protocol_buffer_flush_due.is_some()
        {
            return;
        }
        self.keyboard_protocol_buffer_flush_due =
            Some(self.now() + KEYBOARD_PROTOCOL_RESPONSE_FRAGMENT_TIMEOUT_MS);
    }

    fn forward_input_sequence(&mut self, sequence: &str) {
        if self.input_handler.is_none() {
            return;
        }
        let should_detect =
            sequence == "\r" && (is_apple_terminal_session() || node_platform() == "win32");
        let shift = should_detect && is_native_modifier_pressed(ModifierKey::Shift);
        let input = normalize_native_shift_enter_input(sequence, should_detect, shift);
        if let Some(handler) = self.input_handler.as_mut() {
            handler(&input);
        }
    }

    fn enable_modify_other_keys(&mut self) {
        if self.kitty_protocol_active || self.modify_other_keys_active {
            return;
        }
        self.raw_write("\x1b[>4;2m");
        self.modify_other_keys_active = true;
    }

    fn disable_modify_other_keys(&mut self) {
        if !self.modify_other_keys_active {
            return;
        }
        self.raw_write("\x1b[>4;0m");
        self.modify_other_keys_active = false;
    }

    /// On Windows, ENABLE_VIRTUAL_TERMINAL_INPUT makes the console send VT sequences for
    /// modified keys (e.g. \`\x1b[Z\` for Shift+Tab).
    fn enable_windows_vt_input(&self) {
        if let Some(helper) = self.console_helper() {
            let _ = helper.enable_virtual_terminal_input();
        }
    }

    fn console_helper(&self) -> Option<Arc<dyn NativePlatformHelper>> {
        if self.native_platform.is_some() {
            return self.native_platform.clone();
        }
        if node_platform() != "win32" {
            return None;
        }
        get_native_platform_helper()
    }

    /// A Windows console starts in the OEM code page with VT processing off, so every escape the
    /// renderer writes would be printed literally and non-ASCII text would be mojibake. Enable
    /// UTF-8 output plus `ENABLE_VIRTUAL_TERMINAL_PROCESSING` before the first write;
    /// [`Self::restore_windows_console_output`] puts the previous state back.
    fn enable_windows_vt_output(&mut self) {
        // Already on since the alternate screen was entered: enabling again would save the TUI's own
        // state as the one to restore.
        if self.console_output_changed {
            return;
        }
        if let Some(helper) = self.console_helper() {
            let _ = helper.enable_virtual_terminal_output();
            self.console_output_changed = true;
        }
    }

    /// Waits until the terminal is stopped and the alternate screen is closed. The renderer closes
    /// that screen after `stop`, and without VT processing the console would print the sequence.
    fn restore_windows_console_output(&mut self) {
        if self.started || self.alt_screen_open || !self.console_output_changed {
            return;
        }
        self.console_output_changed = false;
        if let Some(helper) = self.console_helper() {
            helper.restore_console_output();
        }
    }

    /// Puts back everything `start` changed. `abandoned` means the renderer never ran its own stop
    /// (a panic, an early return), so the modes it turned on are reset here too. Those writes go
    /// around the protocol reset in the order the screens need: Kitty keeps one keyboard stack per
    /// screen, so the pop must reach the alternate screen before it closes.
    fn release(&mut self, abandoned: bool) -> Result<(), TerminalError> {
        self.settle_cursor_query(None);
        if let Some(stop) = self.stop_external_stderr_observation.take() {
            stop();
        }
        if abandoned {
            self.raw_write(&format!(
                "{DISABLE_MOUSE}{DISABLE_TERMINAL_COLOR_SCHEME_NOTIFICATIONS}"
            ));
        }
        if self.clear_progress_interval() {
            self.raw_write(TERMINAL_PROGRESS_CLEAR_SEQUENCE);
        }
        self.raw_write("\x1b[?2004l");
        self.disable_keyboard_protocols();
        if abandoned {
            // Leaving an alternate screen that is not open would move the cursor, so the main screen
            // instead drops what is left of the frame below the cursor.
            let screen = if self.alt_screen_open {
                EXIT_ALT_SCREEN
            } else {
                "\r\n\x1b[J"
            };
            self.raw_write(&format!("\x1b[0m{FRAME_END}{screen}\x1b[?25h"));
            self.alt_screen_open = false;
        }
        if let Some(mut buffer) = self.stdin_buffer.take() {
            buffer.destroy();
        }
        self.stdin_data_listening = false;
        self.input_handler = None;
        self.resize_handler = None;
        // Pause stdin so buffered input (e.g. Ctrl+D) is not re-read after raw mode ends.
        self.io.pause();
        let restored = self.io.set_raw_mode(self.was_raw);
        self.remove_external_stdout_guard();
        if let Some(helper) = self.console_helper() {
            // After raw mode: both are bits of the same input mode.
            helper.restore_console_input();
        }
        self.schedule_stdin_error_handler_cleanup();
        self.started = false;
        self.restore_windows_console_output();
        match restored {
            Err(error) if !is_dead_terminal_error(&error) => Err(error),
            _ => Ok(()),
        }
    }

    fn disable_keyboard_protocols(&mut self) {
        let should_disable_kitty_protocol =
            self.keyboard_protocol_pushed || self.kitty_protocol_active;
        self.clear_keyboard_protocol_negotiation_buffer();
        if should_disable_kitty_protocol {
            self.raw_write("\x1b[<u");
            self.keyboard_protocol_pushed = false;
            self.kitty_protocol_active = false;
            set_kitty_protocol_active(false);
        }
        self.disable_modify_other_keys();
    }

    fn schedule_stdin_error_handler_cleanup(&mut self) {
        if self.stdin_error_subscription.is_none() || self.stdin_error_cleanup_due.is_some() {
            return;
        }
        // Keep the guard armed briefly past stop(): a late PTY failure racing the exit path
        // must not crash the process after the TUI tore down.
        self.stdin_error_cleanup_due = Some(self.now() + STDIN_ERROR_HANDLER_GRACE_MS);
    }

    fn clear_progress_interval(&mut self) -> bool {
        self.progress_due.take().is_some()
    }

    /// The stdin wait `pump(max_wait_ms)` uses: `max_wait_ms`, cut short by the next due timer.
    pub fn input_wait_ms(&self, max_wait_ms: u64) -> u64 {
        let now = self.now();
        self.next_timer_deadline()
            .map_or(max_wait_ms, |due| due.saturating_sub(now).min(max_wait_ms))
    }

    /// Reads stdin for up to \`max_wait_ms\` (bounded by the next timer), feeds it, fires due
    /// timers and reports resizes: one turn of senpi's event loop.
    pub fn pump(&mut self, max_wait_ms: u64) -> Result<(), TerminalError> {
        let wait = self.input_wait_ms(max_wait_ms);
        match self.io.read_input(wait) {
            Ok(Some(bytes)) => self.feed(bytes.as_slice()),
            Ok(None) => {}
            Err(error) => dispatch_stdin_error(error)?,
        }
        self.run_due_timers();
        self.check_resize();
        Ok(())
    }

    /// The \`process.stdout\` "resize" event: compares the tty size with the last one seen.
    pub fn check_resize(&mut self) {
        let size = self.io.size();
        if size == self.last_size {
            return;
        }
        self.last_size = size;
        if let Some(handler) = self.resize_handler.as_mut() {
            handler();
        }
    }

    fn earliest_due_timer(&self) -> Option<(u64, DueTimer)> {
        let query = self.cursor_query.as_ref();
        [
            self.stdin_buffer
                .as_ref()
                .and_then(StdinBuffer::deadline)
                .map(|d| (d, DueTimer::StdinBuffer)),
            self.keyboard_protocol_buffer_flush_due
                .map(|d| (d, DueTimer::NegotiationFlush)),
            query
                .and_then(|q| q.tmux_second_read)
                .map(|(d, _)| (d, DueTimer::TmuxSecondRead)),
            query.map(|q| (q.timer_due, DueTimer::CursorTimeout)),
            self.progress_due.map(|d| (d, DueTimer::Progress)),
            self.stdin_error_cleanup_due
                .map(|d| (d, DueTimer::StdinErrorCleanup)),
        ]
        .into_iter()
        .flatten()
        .min_by_key(|(due, _)| *due)
    }

    fn fire(&mut self, timer: DueTimer) {
        match timer {
            DueTimer::StdinBuffer => {
                if let Some(buffer) = self.stdin_buffer.as_mut() {
                    let events = buffer.fire_timer();
                    self.handle_stdin_events(events);
                }
            }
            DueTimer::NegotiationFlush => {
                self.keyboard_protocol_buffer_flush_due = None;
                self.flush_keyboard_protocol_negotiation_buffer_as_input(true);
            }
            DueTimer::TmuxSecondRead => {
                let Some(pending) = self.cursor_query.as_mut() else {
                    return;
                };
                let Some((_, first)) = pending.tmux_second_read.take() else {
                    return;
                };
                let pane = pending.tmux_pane.clone().unwrap_or_default();
                let deadline = pending.deadline;
                let position = finish_tmux_cursor_query(
                    &pane,
                    deadline,
                    self.tmux_exec_file.as_ref(),
                    self.clock.as_ref(),
                    first,
                );
                self.finish_tmux_query(position);
            }
            DueTimer::CursorTimeout => {
                // CPR has no request id: after a timeout a late reply cannot safely be
                // associated with a newer query. Stay fail-closed until the next start.
                self.cursor_query_timed_out = true;
                self.settle_cursor_query(None);
            }
            DueTimer::Progress => {
                self.progress_due = Some(self.now() + TERMINAL_PROGRESS_KEEPALIVE_MS);
                self.raw_write(TERMINAL_PROGRESS_ACTIVE_SEQUENCE);
            }
            DueTimer::StdinErrorCleanup => {
                self.stdin_error_cleanup_due = None;
                if let Some(id) = self.stdin_error_subscription.take() {
                    unsubscribe_from_stdin_errors(id);
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DueTimer {
    StdinBuffer,
    NegotiationFlush,
    TmuxSecondRead,
    CursorTimeout,
    Progress,
    StdinErrorCleanup,
}

enum NegotiationRead {
    Sequence(KeyboardProtocolNegotiationSequence, String),
    Pending,
    None,
}

impl Drop for ProcessTerminal {
    /// The owner unwound or returned without `stop` (or before the renderer left the alternate
    /// screen). This is the place to restore, not the panic hook: panics are also caught on purpose.
    fn drop(&mut self) {
        if self.started || self.alt_screen_open {
            // Nobody is left to report a failed raw-mode switch to.
            let _ = self.release(true);
        }
        if let Some(id) = self.stdin_error_subscription.take() {
            unsubscribe_from_stdin_errors(id);
        }
        self.remove_external_stdout_guard();
    }
}

impl Terminal for ProcessTerminal {
    fn start(&mut self, on_input: InputHandler, on_resize: ResizeHandler) {
        self.started = true;
        self.enable_windows_vt_output();
        self.install_external_stdout_guard();
        self.install_external_stderr_observer();
        self.keyboard_negotiation_settled = !keyboard_enhancement_enabled();
        self.cursor_query_timed_out = false;
        self.discarding_private_response = false;
        self.input_handler = Some(on_input);
        self.resize_handler = Some(on_resize);

        self.was_raw = self.io.is_raw();
        // senpi ignores setRawMode's absence; a failing raw-mode switch leaves cooked input.
        let _ = self.io.set_raw_mode(true);
        self.io.resume();

        // A vanished controlling PTY fails the next stdin read with EIO; keep it from killing
        // the process. Swallow only, so input resumes if this pgrp regains the foreground.
        self.stdin_error_cleanup_due = None;
        if self.stdin_error_subscription.is_none() {
            self.stdin_error_subscription = Some(subscribe_to_stdin_errors());
        }

        self.raw_write("\x1b[?2004h");
        self.last_size = self.io.size();
        // Dimensions may be stale after suspend/resume (SIGWINCH is lost while stopped).
        self.io.refresh_dimensions();
        self.enable_windows_vt_input();
        self.query_and_enable_kitty_protocol();
    }

    fn stop(&mut self) -> Result<(), TerminalError> {
        self.release(false)
    }

    fn drain_input(&mut self, max_ms: u64, idle_ms: u64) {
        let had_enhanced_keys = self.kitty_protocol_active || self.modify_other_keys_active;
        self.disable_keyboard_protocols();
        let previous_handler = self.input_handler.take();
        let end_time = self.now() + max_ms;
        if had_enhanced_keys {
            let mut last_data_time = self.now();
            loop {
                let now = self.now();
                if end_time <= now || now.saturating_sub(last_data_time) >= idle_ms {
                    break;
                }
                match self.io.read_input(idle_ms.min(end_time - now)) {
                    Ok(Some(bytes)) => {
                        last_data_time = self.now();
                        self.feed(bytes.as_slice());
                    }
                    Ok(None) => {}
                    // A detached terminal has nothing left to drain.
                    Err(_) => break,
                }
            }
        } else {
            // Without an active enhanced keyboard protocol, the terminal cannot emit late
            // key-release escape sequences after disable; drain any already-buffered bytes
            // non-blockingly so pending input does not leak to the parent shell.
            while self.now() < end_time {
                match self.io.read_input(0) {
                    Ok(Some(bytes)) => self.feed(bytes.as_slice()),
                    Ok(None) | Err(_) => break,
                }
            }
        }
        self.input_handler = previous_handler;
    }

    fn query_cursor_position(&mut self) -> Option<CursorQueryTicket> {
        if let Some(pending) = &self.cursor_query {
            return Some(pending.ticket.clone());
        }
        if self.input_handler.is_none() || self.cursor_query_timed_out {
            return Some(CursorQueryTicket::resolved(None));
        }
        let ticket = CursorQueryTicket::default();
        let now = self.now();
        self.cursor_query = Some(PendingCursorQuery {
            ticket: ticket.clone(),
            timer_due: now + CURSOR_QUERY_TIMEOUT_MS,
            issued: false,
            tmux_pane: process_env::var("TMUX_PANE"),
            deadline: now + CURSOR_QUERY_TIMEOUT_MS,
            tmux_second_read: None,
        });
        self.issue_cursor_query();
        Some(ticket)
    }

    fn observe_external_writes(
        &mut self,
        listener: ExternalWriteListener,
    ) -> Option<Box<dyn FnOnce()>> {
        self.next_observer_id += 1;
        let id = self.next_observer_id;
        self.external_write_observers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((id, listener));
        if self.input_handler.is_some() {
            self.install_external_stdout_guard();
            self.install_external_stderr_observer();
        }
        let observers = Arc::clone(&self.external_write_observers);
        Some(Box::new(move || {
            observers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .retain(|(existing, _)| *existing != id);
        }))
    }

    fn write(&mut self, data: &str) {
        let opens_alt_screen = data
            .rfind(ALT_SCREEN_SWITCH)
            .map(|at| data[at..].starts_with(ENTER_ALT_SCREEN));
        if opens_alt_screen == Some(true) {
            // The renderer enters the alternate screen before `start`: the console must already obey
            // the sequence, and an owner that never reaches `start` still needs the mode it had.
            if !self.started {
                self.was_raw = self.io.is_raw();
            }
            self.enable_windows_vt_output();
        }
        self.raw_write(data);
        if let Some(open) = opens_alt_screen {
            self.alt_screen_open = open;
            ALT_SCREEN_OPEN.store(open, Ordering::SeqCst);
            self.restore_windows_console_output();
        }
        if !self.write_log_path.is_empty()
            && let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.write_log_path)
        {
            // Logging errors are ignored.
            let _ = file.write_all(data.as_bytes());
        }
    }

    fn columns(&self) -> u16 {
        dimension(self.io.size().map(|s| s.0), "COLUMNS", 80)
    }

    fn rows(&self) -> u16 {
        dimension(self.io.size().map(|s| s.1), "LINES", 24)
    }

    fn kitty_protocol_active(&self) -> bool {
        self.kitty_protocol_active
    }

    fn move_by(&mut self, lines: i64) {
        match lines.cmp(&0) {
            std::cmp::Ordering::Greater => self.raw_write(&format!("\x1b[{lines}B")),
            std::cmp::Ordering::Less => self.raw_write(&format!("\x1b[{}A", lines.unsigned_abs())),
            std::cmp::Ordering::Equal => {}
        }
    }

    fn hide_cursor(&mut self) {
        self.raw_write("\x1b[?25l");
    }

    fn show_cursor(&mut self) {
        self.raw_write("\x1b[?25h");
    }

    fn clear_line(&mut self) {
        self.raw_write("\x1b[K");
    }

    fn clear_from_cursor(&mut self) {
        self.raw_write("\x1b[J");
    }

    fn clear_screen(&mut self) {
        self.raw_write("\x1b[2J\x1b[H");
    }

    fn set_title(&mut self, title: &str) {
        // Control characters are stripped so a title cannot terminate the OSC early.
        let sanitized = TITLE_CONTROL_PATTERN.replace_all(title, "");
        self.raw_write(&format!("\x1b]0;{sanitized}\x07"));
    }

    fn set_progress(&mut self, active: bool) {
        if active {
            self.raw_write(TERMINAL_PROGRESS_ACTIVE_SEQUENCE);
            if self.progress_due.is_none() {
                self.progress_due = Some(self.now() + TERMINAL_PROGRESS_KEEPALIVE_MS);
            }
        } else {
            self.clear_progress_interval();
            self.raw_write(TERMINAL_PROGRESS_CLEAR_SEQUENCE);
        }
    }

    fn next_timer_deadline(&self) -> Option<u64> {
        self.earliest_due_timer().map(|(due, _)| due)
    }

    fn run_due_timers(&mut self) {
        while let Some((due, timer)) = self.earliest_due_timer() {
            if due > self.now() {
                break;
            }
            self.fire(timer);
        }
    }
}

/// \`stdout.columns || Number(env) || fallback\`.
fn dimension(tty: Option<u16>, env_name: &str, fallback: u16) -> u16 {
    if let Some(value) = tty.filter(|v| *v > 0) {
        return value;
    }
    let from_env = process_env::var(env_name).map_or(f64::NAN, |v| js_number(&v));
    if from_env.is_finite() && from_env >= 1.0 && from_env <= f64::from(u16::MAX) {
        // Truncation mirrors the integer column count the renderer consumes.
        return from_env as u16;
    }
    fallback
}

#[cfg(test)]
#[path = "terminal_tests.rs"]
mod tests;
