use crate::session_input::PtyInput;
use crate::session_threads::{spawn_reader, spawn_timeout, OutputReader, OutputSource, TimeoutGuard};
use crate::signals::{ProcessTree, PtySignal};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize};
use std::fmt::{Display, Formatter};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

pub type PtyResult<T> = Result<T, PtyError>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PtyError {
    /// The system gave no pseudo terminal, so the command was not started.
    Unavailable(String),
    /// The session ended; there is nothing left to write to or to signal.
    Closed,
    Failed(String),
}

impl PtyError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self::Failed(message.into())
    }
}

impl Display for PtyError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable(message) | Self::Failed(message) => message.fmt(formatter),
            Self::Closed => "pty session is closed".fmt(formatter),
        }
    }
}

impl std::error::Error for PtyError {}

impl From<std::io::Error> for PtyError {
    fn from(error: std::io::Error) -> Self {
        Self::new(error.to_string())
    }
}

#[derive(Debug, Clone)]
pub struct PtySessionOptions {
    pub command: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
    /// Variables whose value is not UTF-8, set before `env`, which wins over them.
    pub non_utf8_env: Vec<(String, std::ffi::OsString)>,
    /// Variables the child must not inherit from this process (an `undefined` entry in the
    /// upstream env record); a later `env` for the same key sets it again.
    pub env_remove: Vec<String>,
    /// Give the child only `env`, with nothing inherited from this process or, on Windows, from
    /// the registry.
    pub exact_env: bool,
    pub cols: u16,
    pub rows: u16,
    pub timeout: Option<Duration>,
}

impl PtySessionOptions {
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            args: Vec::new(),
            cwd: None,
            env: Vec::new(),
            non_utf8_env: Vec::new(),
            env_remove: Vec::new(),
            exact_env: false,
            cols: 80,
            rows: 24,
            timeout: None,
        }
    }

    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        let key = key.into();
        self.env_remove.retain(|removed| removed != &key);
        self.env.push((key, value.into()));
        self
    }

    /// Unset `key` in the child, whether inherited or set earlier through `env`.
    pub fn env_remove(mut self, key: impl Into<String>) -> Self {
        let key = key.into();
        self.env.retain(|(name, _)| name != &key);
        self.env_remove.push(key);
        self
    }

    /// Start the child from an empty environment, so it sees only what `env` sets.
    pub fn exact_env(mut self) -> Self {
        self.exact_env = true;
        self
    }

    /// Refuse a `cwd` that is not a directory; without a `cwd` there is nothing to check.
    pub fn check_cwd(&self) -> PtyResult<()> {
        match self.cwd.as_ref().filter(|cwd| !cwd.is_dir()) {
            Some(cwd) => Err(PtyError::new(format!(
                "Working directory does not exist: {}\nCannot execute bash commands.",
                cwd.display()
            ))),
            None => Ok(()),
        }
    }

    pub fn size(mut self, cols: u16, rows: u16) -> Self {
        self.cols = cols;
        self.rows = rows;
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtyExit {
    pub exit_code: Option<i32>,
    pub cancelled: bool,
    pub timed_out: bool,
}

pub struct PtySession {
    shared: Arc<Shared>,
    child: Option<Box<dyn Child + Send + Sync>>,
    /// Recorded at spawn: `child` is moved into the waiter by `wait_in_background`.
    pid: Option<u32>,
    /// The armed deadline. Dropping it stops the deadline thread, so it is cleared as soon as the
    /// session ended or was killed; only `Drop` keeps it armed for a child that is still running.
    timeout: Option<TimeoutGuard>,
    #[cfg(windows)]
    user_wrote: Arc<AtomicBool>,
    exit: Option<PtyExit>,
}

/// What the session shares with its waiter, its deadline and its output reader.
struct Shared {
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    input: Arc<PtyInput>,
    reader: Mutex<Option<OutputReader>>,
    tree: Arc<ProcessTree>,
    cancelled: Arc<AtomicBool>,
    timed_out: Arc<AtomicBool>,
    terminal_held: AtomicBool,
}

impl PtySession {
    pub fn start(
        opts: PtySessionOptions,
        mut on_chunk: impl FnMut(&[u8]) + Send + 'static,
    ) -> PtyResult<Self> {
        opts.check_cwd()?;
        let pty_system = portable_pty::native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: opts.rows,
                cols: opts.cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|error| PtyError::Unavailable(error.to_string()))?;

        let mut command = CommandBuilder::new(&opts.command);
        command.args(&opts.args);
        if let Some(cwd) = &opts.cwd {
            command.cwd(cwd);
        }
        if opts.exact_env {
            command.env_clear();
        }
        for (key, value) in &opts.non_utf8_env {
            command.env(key, value);
        }
        for (key, value) in &opts.env {
            command.env(key, value);
        }
        for key in &opts.env_remove {
            command.env_remove(key);
        }

        let output = OutputSource::open(&*pair.master)?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|error| PtyError::new(error.to_string()))?;
        let child = pair
            .slave
            .spawn_command(command)
            .map_err(|error| PtyError::new(error.to_string()))?;
        let pid = child.process_id();
        let tree = Arc::new(ProcessTree::new(&*pair.master, &*child)?);
        let cancelled = Arc::new(AtomicBool::new(false));
        let timed_out = Arc::new(AtomicBool::new(false));
        let input = Arc::new(PtyInput::new(writer));
        #[cfg(windows)]
        let user_wrote = Arc::new(AtomicBool::new(false));

        // On Windows, portable-pty's ConPTY is created with PSEUDOCONSOLE_INHERIT_CURSOR, so it
        // emits a DSR cursor-position query (ESC[6n) at startup and withholds the child's output
        // until a terminal answers it. A raw byte pipe has no terminal, so the reader answers the
        // startup handshake itself (see answer_conpty_cursor_query); the window closes on the first
        // consumer write so later DSR queries pass through to the consumer.
        #[cfg(windows)]
        let reader_input = Arc::clone(&input);
        #[cfg(windows)]
        let reader_user_wrote = Arc::clone(&user_wrote);
        #[cfg(windows)]
        let mut dsr_tail: Vec<u8> = Vec::new();
        #[cfg(windows)]
        let mut dsr_answered_initial = false;
        #[cfg(windows)]
        let mut conpty_filter = ConPtyFilter::new();
        let reader = spawn_reader(output, move |chunk| {
            #[cfg(windows)]
            answer_conpty_cursor_query(
                chunk,
                &mut dsr_tail,
                &mut dsr_answered_initial,
                &reader_input,
                &reader_user_wrote,
            );
            #[cfg(windows)]
            {
                let filtered = if chunk.is_empty() {
                    conpty_filter.flush()
                } else {
                    conpty_filter.process(chunk)
                };
                if !filtered.is_empty() {
                    on_chunk(&filtered);
                }
            }
            #[cfg(not(windows))]
            if !chunk.is_empty() {
                on_chunk(chunk);
            }
        });

        let timeout = opts.timeout.map(|timeout| {
            let (tree, cancelled, timed_out) =
                (Arc::clone(&tree), Arc::clone(&cancelled), Arc::clone(&timed_out));
            spawn_timeout(timeout, move || {
                // A refused kill is still a passed deadline; only a session that already ended is not.
                if !cancelled.load(Ordering::SeqCst) && tree.signal(PtySignal::Kill) != Err(PtyError::Closed)
                {
                    timed_out.store(true, Ordering::SeqCst);
                }
            })
        });

        Ok(Self {
            shared: Arc::new(Shared {
                master: Mutex::new(Some(pair.master)),
                input,
                reader: Mutex::new(Some(reader)),
                tree,
                cancelled,
                timed_out,
                terminal_held: AtomicBool::new(false),
            }),
            child: Some(child),
            pid,
            timeout,
            #[cfg(windows)]
            user_wrote,
            exit: None,
        })
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// The process group the session's signals target (the PTY's foreground group on Unix, else
    /// the child pid), as resolved at spawn; `None` when the backend exposes neither.
    pub fn process_group(&self) -> Option<u32> {
        self.shared
            .tree
            .process_group()
            .filter(|group| *group > 0)
            .map(|group| group as u32)
    }

    #[cfg(all(test, unix))]
    pub(crate) fn timeout_armed(&self) -> bool {
        self.timeout.is_some()
    }

    #[cfg(all(test, windows))]
    pub(crate) fn release_deadline(&mut self) {
        self.timeout = None;
    }

    /// Act as if Windows had refused the job.
    #[cfg(all(test, windows))]
    pub(crate) fn forget_job(&self) {
        self.shared.tree.forget_job();
    }

    /// Reap the shell without ending the session, as the waiter does before it drains the output.
    #[cfg(test)]
    pub(crate) fn reap_shell(&mut self) {
        let mut child = self.child.take().expect("a running shell");
        child.wait().expect("the exit of the shell");
        #[cfg(unix)]
        self.shared.tree.set_reaped();
    }

    /// Whether the session ended while a detached process still had its terminal open. Such a
    /// process was not killed: it left the session, and its parent is gone.
    pub fn terminal_held(&self) -> bool {
        self.shared.terminal_held.load(Ordering::SeqCst)
    }

    /// Whether the command was killed without a job object, which Windows had refused. What it left
    /// in the background is not found then and may still run.
    pub fn kill_may_have_missed(&self) -> bool {
        self.shared.tree.kill_may_have_missed()
    }

    pub fn write(&mut self, bytes: &[u8]) -> PtyResult<()> {
        if self.shared.tree.is_closed() {
            return Err(PtyError::Closed);
        }
        // The first consumer write closes the ConPTY cursor-query auto-answer window.
        #[cfg(windows)]
        self.user_wrote.store(true, Ordering::SeqCst);
        self.shared.input.send(bytes)
    }

    pub fn resize(&self, cols: u16, rows: u16) -> PtyResult<()> {
        self.shared
            .master
            .lock()
            .map_err(|_| PtyError::new("pty master lock poisoned"))?
            .as_ref()
            .ok_or(PtyError::Closed)?
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|error| PtyError::new(error.to_string()))
    }

    /// Send HUP, INT, TERM or KILL, with or without the SIG prefix.
    ///
    /// Windows has no signals: INT is typed into the console as Ctrl+C, and every other one, TERM
    /// included, ends the processes at once without a chance to clean up.
    pub fn signal(&mut self, signal: &str) -> PtyResult<()> {
        let signal = PtySignal::parse(signal)?;
        #[cfg(windows)]
        if signal == PtySignal::Interrupt {
            return self.shared.input.send(b"\x03");
        }
        self.shared.tree.signal(signal)
    }

    /// End the command with everything it started. An error means that something was not killed; a
    /// session that already ended needs no kill.
    pub fn kill(&mut self) -> PtyResult<()> {
        self.shared.cancelled.store(true, Ordering::SeqCst);
        let result = self.shared.tree.signal(PtySignal::Kill);
        if matches!(result, Ok(()) | Err(PtyError::Closed)) {
            self.timeout = None;
            return Ok(());
        }
        // Still running, so the deadline stays in force.
        self.shared.cancelled.store(false, Ordering::SeqCst);
        result
    }

    pub fn wait(&mut self) -> PtyResult<PtyExit> {
        if let Some(exit) = &self.exit {
            self.timeout = None;
            return Ok(exit.clone());
        }
        let child = self.child.take().ok_or(PtyError::Closed)?;
        let exit = self.shared.run_to_end(child, self.timeout.take())?;
        self.exit = Some(exit.clone());
        Ok(exit)
    }

    pub fn wait_in_background(&mut self) -> PtyResult<JoinHandle<PtyResult<PtyExit>>> {
        if let Some(exit) = &self.exit {
            let exit = exit.clone();
            return Ok(std::thread::spawn(move || Ok(exit)));
        }
        let child = self.child.take().ok_or(PtyError::Closed)?;
        let shared = Arc::clone(&self.shared);
        // The waiter owns the deadline while the session runs.
        let timeout = self.timeout.take();
        Ok(std::thread::spawn(move || shared.run_to_end(child, timeout)))
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        // A session only reaches here with its deadline still armed when the child was never reaped
        // (every reap and every kill clears it first), so detaching is what keeps an abandoned
        // child under the deadline instead of cancelling the one thread that can still kill it.
        if let Some(timeout) = self.timeout.take() {
            timeout.detach();
        }
    }
}

impl Shared {
    /// Wait for the shell, deliver its last output and end the session. Until then the deadline and
    /// signals still work: a process of the command can outlive the shell.
    fn run_to_end(
        &self,
        mut child: Box<dyn Child + Send + Sync>,
        timeout: Option<TimeoutGuard>,
    ) -> PtyResult<PtyExit> {
        let status = match child.wait() {
            Ok(status) => status,
            Err(error) => {
                // An unreaped child keeps the deadline, which can still end the command.
                if let Some(timeout) = timeout {
                    timeout.detach();
                }
                return Err(PtyError::from(error));
            }
        };
        self.drain_output();
        self.tree.close();
        // Waits for a deadline that is firing right now, so `timed_out` is final afterwards.
        drop(timeout);
        let timed_out = self.timed_out.load(Ordering::SeqCst);
        Ok(PtyExit {
            exit_code: Some(status.exit_code() as i32),
            cancelled: self.cancelled.load(Ordering::SeqCst) || timed_out,
            timed_out,
        })
    }

    /// POSIX ends the output when every process closed the terminal, which one that left the session
    /// may never do, so the wait is bounded. It comes before dropping portable-pty's writer: its Drop
    /// writes newline/EOT, which must not be echoed into the raw output stream.
    #[cfg(unix)]
    fn drain_output(&self) {
        self.tree.set_reaped();
        if let Some(reader) = lock(&self.reader).take() {
            let terminal_closed = reader.finish(&self.tree);
            self.terminal_held.store(!terminal_closed, Ordering::SeqCst);
        }
        self.input.close();
        lock(&self.master).take();
    }

    /// The ConPTY output pipe never ends just because the shell exited. Closing the pseudo console
    /// ends it and every process still attached to it, so no process can hold this terminal.
    #[cfg(windows)]
    fn drain_output(&self) {
        // Nothing to report when it fails: the leftovers then end with the session.
        let _ = self.tree.keep_leftovers();
        self.input.close();
        lock(&self.master).take();
        if let Some(reader) = lock(&self.reader).take() {
            reader.finish();
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Answer ConPTY's startup DSR cursor-position query so the child's withheld output is released.
///
/// portable-pty 0.9's ConPTY is created with PSEUDOCONSOLE_INHERIT_CURSOR, which makes it emit
/// `ESC[6n` at startup and hold back the child's output until a terminal replies with a
/// cursor-position report. senpi-pty is a raw byte pipe with no terminal attached, so it answers the
/// startup handshake on the consumer's behalf. The reply window is bounded: the very first query is
/// always answered (so a consumer that writes immediately cannot race past the handshake), and
/// further queries are answered only until the first consumer write — afterwards DSR queries pass
/// through untouched so a consumer that is itself a terminal owns the exchange.
#[cfg(windows)]
fn answer_conpty_cursor_query(
    chunk: &[u8],
    tail: &mut Vec<u8>,
    answered_initial: &mut bool,
    input: &PtyInput,
    user_wrote: &Arc<AtomicBool>,
) {
    const DSR_CURSOR_QUERY: &[u8] = b"\x1b[6n";
    const CPR_RESPONSE: &[u8] = b"\x1b[1;1R";

    // Prepend the few bytes carried from the previous read so a query split across reads is still
    // detected, then keep the trailing bytes that could start the next boundary-straddling match.
    let mut window = std::mem::take(tail);
    window.extend_from_slice(chunk);
    let seen = window
        .windows(DSR_CURSOR_QUERY.len())
        .any(|candidate| candidate == DSR_CURSOR_QUERY);
    let keep = DSR_CURSOR_QUERY.len() - 1;
    *tail = if window.len() > keep {
        window[window.len() - keep..].to_vec()
    } else {
        window
    };

    if !seen || (*answered_initial && user_wrote.load(Ordering::SeqCst)) {
        return;
    }
    *answered_initial = true;
    let _ = input.send(CPR_RESPONSE);
}

#[cfg(windows)]
struct ConPtyFilter {
    in_preamble: bool,
    buffer: Vec<u8>,
}

#[cfg(windows)]
impl ConPtyFilter {
    fn new() -> Self {
        Self {
            in_preamble: true,
            buffer: Vec::new(),
        }
    }

    fn process(&mut self, chunk: &[u8]) -> Vec<u8> {
        self.buffer.extend_from_slice(chunk);
        let mut out = Vec::new();
        let mut i = 0;
        while i < self.buffer.len() {
            if self.buffer[i] == 0x1b {
                let rem = &self.buffer[i..];
                if let Some(consumed) = self.match_escape(rem) {
                    if consumed == 0 {
                        break;
                    }
                    i += consumed;
                    continue;
                }
                if is_partial_conpty_escape(rem, self.in_preamble) {
                    break;
                }
                self.in_preamble = false;
                out.push(self.buffer[i]);
                i += 1;
            } else {
                self.in_preamble = false;
                out.push(self.buffer[i]);
                i += 1;
            }
        }
        self.buffer.drain(..i);
        out
    }

    fn flush(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.buffer)
    }

    fn match_escape(&self, rem: &[u8]) -> Option<usize> {
        if rem.starts_with(b"\x1b[6n") {
            return Some(4);
        }
        if rem.starts_with(b"\x1b[?9001h") || rem.starts_with(b"\x1b[?9001l") {
            return Some(8);
        }
        if rem.starts_with(b"\x1b[?1004h") || rem.starts_with(b"\x1b[?1004l") {
            return Some(8);
        }
        if self.in_preamble {
            if rem.starts_with(b"\x1b[m") {
                return Some(3);
            }
            if rem.starts_with(b"\x1b[?25h") {
                return Some(6);
            }
            if rem.starts_with(b"\x1b]0;") {
                let mut idx = 4;
                while idx < rem.len() {
                    if rem[idx] == 0x07 {
                        return Some(idx + 1);
                    }
                    if rem[idx] == 0x1b && idx + 1 < rem.len() && rem[idx + 1] == b'\\' {
                        return Some(idx + 2);
                    }
                    idx += 1;
                }
                return Some(0);
            }
        }
        None
    }
}

#[cfg(windows)]
fn is_partial_conpty_escape(rem: &[u8], in_preamble: bool) -> bool {
    const PREFIXES: &[&[u8]] = &[
        b"\x1b[6n",
        b"\x1b[?9001h",
        b"\x1b[?9001l",
        b"\x1b[?1004h",
        b"\x1b[?1004l",
    ];
    for p in PREFIXES {
        if rem.len() < p.len() && p.starts_with(rem) {
            return true;
        }
    }
    if in_preamble {
        const PREAMBLE_PREFIXES: &[&[u8]] = &[b"\x1b[m", b"\x1b[?25h", b"\x1b]0;"];
        for p in PREAMBLE_PREFIXES {
            if rem.len() < p.len() && p.starts_with(rem) {
                return true;
            }
        }
    }
    false
}
