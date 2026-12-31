use crate::conpty_text::ConptyText;
use crate::pipe_fallback::{PipeFallbackSession, should_use_pipe_fallback};
use crate::shared::MAX_SESSION_OUTPUT_CHARS;
use maho_pty::{PtyError, PtyExit, PtyResult, PtySession, PtySessionOptions};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error(transparent)]
    Pty(#[from] maho_pty::PtyError),
    #[error("terminal state lock poisoned")]
    Poisoned,
    #[error("terminal exit waiter panicked")]
    WaiterPanicked,
    #[error("terminal exit wait timed out")]
    WaitTimeout,
    #[error("Cannot create command monitor: monitor registry is disposed.")]
    RegistryDisposed,
}

/// Why a session that ended cannot be reported as killed whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Leftover {
    /// A detached process still holds the terminal. It cannot be told from a daemon the user wants,
    /// so it is named instead of killed.
    HoldsTerminal,
    /// Windows gave the command no job object, so what it left in the background was not found.
    Unknown,
}

#[derive(Debug, PartialEq, Eq)]
pub struct DeltaRead {
    pub text: String,
    pub dropped_chars: usize,
}

#[derive(Default)]
struct OutputState {
    buffer: std::collections::VecDeque<u16>,
    pending_utf8: Vec<u8>,
    dropped_chars: usize,
    consumed: usize,
    /// Set while the output comes from a Windows pseudo console: only the screen gets that stream as
    /// it is, everything else reads the text made from it.
    conpty: Option<ConptyText>,
}

/// `String::from_utf16_lossy` over the retained ring without making it contiguous.
fn lossy_utf16(units: impl Iterator<Item = u16>) -> String {
    char::decode_utf16(units)
        .map(|unit| unit.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

pub struct OutputObserverGuard {
    observers: Arc<Mutex<Vec<tokio::sync::mpsc::UnboundedSender<String>>>>,
    sender: tokio::sync::mpsc::UnboundedSender<String>,
}

#[derive(Clone)]
pub struct TerminalCompletionHandle {
    exit: tokio::sync::watch::Receiver<Option<Result<PtyExit, String>>>,
    output: Arc<Mutex<OutputState>>,
}

impl TerminalCompletionHandle {
    pub fn exit_receiver(&self) -> tokio::sync::watch::Receiver<Option<Result<PtyExit, String>>> {
        self.exit.clone()
    }
    pub fn exit_result(&self) -> Option<PtyExit> {
        self.exit
            .borrow()
            .as_ref()
            .and_then(|result| result.as_ref().ok().cloned())
    }
    pub fn full_output(&self) -> Result<String, RuntimeError> {
        Ok(lossy_utf16(
            self.output
                .lock()
                .map_err(|_| RuntimeError::Poisoned)?
                .buffer
                .iter()
                .copied(),
        ))
    }
    pub fn exit_view(&self) -> crate::tools::context::TerminalExitView {
        crate::tools::context::TerminalExitView::new(
            self.exit_result(),
            self.full_output().unwrap_or_default(),
        )
    }
}
impl OutputObserverGuard {
    pub fn dispose(self) -> bool {
        let Ok(mut observers) = self.observers.lock() else {
            return false;
        };
        let before = observers.len();
        observers.retain(|candidate| !candidate.same_channel(&self.sender));
        observers.len() != before
    }
}

impl OutputState {
    #[cfg(test)]
    fn ingest(&mut self, chunk: &[u8]) -> String {
        let decoded = self.decode(chunk);
        self.append(&decoded);
        decoded
    }

    /// `TextDecoder.decode(chunk, { stream: true })`: a split UTF-8 sequence waits for its tail.
    fn decode(&mut self, chunk: &[u8]) -> String {
        self.pending_utf8.extend_from_slice(chunk);
        let mut decoded = String::new();
        let mut consumed = 0;
        while consumed < self.pending_utf8.len() {
            match std::str::from_utf8(&self.pending_utf8[consumed..]) {
                Ok(text) => {
                    decoded.push_str(text);
                    consumed = self.pending_utf8.len();
                }
                Err(error) => {
                    let end = consumed + error.valid_up_to();
                    if let Ok(text) = std::str::from_utf8(&self.pending_utf8[consumed..end]) {
                        decoded.push_str(text);
                    }
                    consumed = end;
                    if let Some(length) = error.error_len() {
                        decoded.push('\u{fffd}');
                        consumed += length;
                    } else {
                        break;
                    }
                }
            }
        }
        self.pending_utf8.drain(..consumed);
        decoded
    }

    /// `TextDecoder.decode()` at end of stream: an unfinished sequence becomes U+FFFD.
    fn decode_end(&mut self) -> String {
        let tail = String::from_utf8_lossy(&self.pending_utf8).into_owned();
        self.pending_utf8.clear();
        tail
    }

    fn append(&mut self, text: &str) {
        self.buffer.extend(text.encode_utf16());
        let overflow = self.buffer.len().saturating_sub(MAX_SESSION_OUTPUT_CHARS);
        self.buffer.drain(..overflow);
        self.dropped_chars += overflow;
    }

    fn read_delta(&mut self) -> DeltaRead {
        let start = self.consumed.max(self.dropped_chars);
        let dropped = self.dropped_chars.saturating_sub(self.consumed);
        let text = lossy_utf16(self.buffer.range(start - self.dropped_chars..).copied());
        self.consumed = self.dropped_chars + self.buffer.len();
        DeltaRead {
            text,
            dropped_chars: dropped,
        }
    }

    /// Retained output from the first line start within the last `units` units, plus whether it is the
    /// whole buffer. The cut sits right after a `'\n'` so line-local sanitizing is unchanged; an OSC
    /// sequence (the only escape that can span lines) open across the cut falls back to the whole buffer.
    fn tail(&self, units: usize) -> (String, bool) {
        let buffer = &self.buffer;
        let cut = buffer.len().checked_sub(units).and_then(|start| {
            buffer
                .range(start..)
                .position(|unit| *unit == u16::from(b'\n'))
                .map(|offset| start + offset + 1)
        });
        let cut = cut.filter(|&cut| {
            buffer
                .range(..cut)
                .rposition(|unit| *unit == 0x07 || *unit == 0x1b)
                .is_none_or(|index| buffer.get(index + 1) != Some(&u16::from(b']')))
        });
        match cut {
            Some(cut) => (lossy_utf16(buffer.range(cut..).copied()), false),
            None => (lossy_utf16(buffer.iter().copied()), true),
        }
    }
}

type ExitState = Arc<(Mutex<Option<Result<PtyExit, String>>>, Condvar)>;
type OutputObservers = Arc<Mutex<Vec<tokio::sync::mpsc::UnboundedSender<String>>>>;

/// runtime-session.ts `ingest`: retain the text, feed the screen and hand it to the output listeners.
fn deliver(
    state: &mut OutputState,
    text: String,
    screen: &Mutex<Option<crate::screen::TerminalScreen>>,
    listeners: &OutputObservers,
) {
    if text.is_empty() {
        return;
    }
    // PERF-DIVERGENCE(pi-pty runtime-session.ts): `text` is already an owned decoded UTF-8 String,
    // so reuse it directly instead of cloning via `sanitize_string(&text)` on every PTY chunk.
    let mut decoded = text;
    if let Ok(mut screen) = screen.lock()
        && let Some(screen) = screen.as_mut()
    {
        screen.feed(&decoded);
    }
    if let Some(conpty) = &mut state.conpty {
        decoded = conpty.feed(&decoded);
    }
    state.append(&decoded);
    if !decoded.is_empty()
        && let Ok(mut listeners) = listeners.lock()
    {
        let last = listeners.len();
        let mut index = 0;
        listeners.retain(|listener| {
            index += 1;
            let text = if index == last {
                std::mem::take(&mut decoded)
            } else {
                decoded.clone()
            };
            listener.send(text).is_ok()
        });
    }
}

/// How long decoded output may sit in the redactor before held ordinary text is published (upstream `setTimeout(.., 50)`).
const REDACTION_IDLE_FLUSH: Duration = Duration::from_millis(50);

/// `redactSecretsInOutput`: the session's `SecretOutputRedactor` plus the idle-flush timer state. `pushes` counts
/// every push so the flusher restarts its 50 ms window on new output; `done` ends the flusher (exit or dispose).
#[derive(Default)]
struct RedactionState {
    redactor: maho_tools::secret_output_redactor::SecretOutputRedactor,
    pushes: u64,
    pending: bool,
    done: bool,
}
type Redaction = Arc<(Mutex<RedactionState>, Condvar)>;

/// The idle timer: 50 ms after the last push, publish what `flushIdle` releases. Lock order is output, then
/// redaction, the same order the data path takes.
fn spawn_redaction_flusher(
    redaction: Redaction,
    output: Arc<Mutex<OutputState>>,
    screen: Arc<Mutex<Option<crate::screen::TerminalScreen>>>,
    listeners: OutputObservers,
) {
    std::thread::spawn(move || {
        loop {
            let pushes = {
                let (lock, signal) = &*redaction;
                let guard = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let guard = signal
                    .wait_while(guard, |state| !state.pending && !state.done)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if guard.done {
                    return;
                }
                let pushes = guard.pushes;
                let (guard, _) = signal
                    .wait_timeout_while(guard, REDACTION_IDLE_FLUSH, |state| {
                        !state.done && state.pushes == pushes
                    })
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if guard.done {
                    return;
                }
                if guard.pushes != pushes {
                    continue;
                }
                pushes
            };
            let Ok(mut state) = output.lock() else {
                return;
            };
            let text = {
                let mut guard = redaction
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if guard.done {
                    return;
                }
                if guard.pushes != pushes {
                    continue;
                }
                guard.pending = false;
                guard.redactor.flush_idle()
            };
            deliver(&mut state, text, &screen, &listeners);
        }
    });
}

/// The PTY data path (`onData`): decode, pass through the redactor when it is on (arming the idle
/// timer), then retain, project and publish what it releases.
fn ingest_chunk(
    state: &mut OutputState,
    chunk: &[u8],
    redaction: Option<&Redaction>,
    screen: &Mutex<Option<crate::screen::TerminalScreen>>,
    listeners: &OutputObservers,
) {
    let decoded = state.decode(chunk);
    let text = match redaction {
        Some(redaction) => {
            let mut guard = redaction
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let text = guard.redactor.push(&decoded);
            guard.pushes += 1;
            guard.pending = true;
            drop(guard);
            redaction.1.notify_all();
            text
        }
        None => decoded,
    };
    deliver(state, text, screen, listeners);
}

/// `onExit`: stop the idle timer and publish what the redactor still holds (`push(decode()) + finish()`).
fn finish_redaction(
    state: &mut OutputState,
    redaction: &Redaction,
    screen: &Mutex<Option<crate::screen::TerminalScreen>>,
    listeners: &OutputObservers,
) {
    let tail = state.decode_end();
    let text = {
        let mut guard = redaction
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.done = true;
        let pushed = guard.redactor.push(&tail);
        pushed + &guard.redactor.finish()
    };
    redaction.1.notify_all();
    deliver(state, text, screen, listeners);
}

fn stop_redaction(redaction: Option<&Redaction>) {
    if let Some(redaction) = redaction {
        redaction
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .done = true;
        redaction.1.notify_all();
    }
}

// Both notification surfaces share one linearization point, including poisoned cleanup.
fn settle_exit(
    exit: &ExitState,
    sender: &tokio::sync::watch::Sender<Option<Result<PtyExit, String>>>,
    result: Result<PtyExit, String>,
) {
    let mut state = exit
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if state.is_some() {
        return;
    }
    *state = Some(result.clone());
    sender.send_replace(Some(result));
    exit.1.notify_all();
}

/// A session that exited between the state check and the signal is already stopped. Anything else
/// that went wrong means that the command may still run, and is reported.
fn signal_outcome(result: PtyResult<()>, exited: bool) -> PtyResult<()> {
    match result {
        Err(PtyError::Closed) => Ok(()),
        Err(_) if exited => Ok(()),
        result => result,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalScreenSnapshot {
    pub cols: u16,
    pub rows: u16,
    pub visible_grid: Vec<String>,
    pub scrollback: Vec<String>,
    pub cursor: (u16, u16),
}

enum TerminalSessionBackend {
    Native(PtySession),
    PipeFallback(PipeFallbackSession),
}

impl TerminalSessionBackend {
    fn pid(&self) -> Option<u32> {
        match self {
            Self::Native(session) => session.pid(),
            Self::PipeFallback(session) => Some(session.pid()),
        }
    }
}

type ExitWaiter = std::thread::JoinHandle<PtyResult<PtyExit>>;

/// Start the command in a PTY, or on plain pipes when `force_pipe` asks for that or the system has no
/// PTY to give (a container without `/dev/pts`). Any other failure is the command's own and is not
/// tried a second time.
///
/// DIVERGENCE(pty/src/session.ts): upstream has no command execution at all without a PTY.
fn open_backend<C>(
    options: PtySessionOptions,
    on_chunk: C,
    force_pipe: bool,
    open_pty: impl FnOnce(PtySessionOptions, C) -> PtyResult<PtySession>,
) -> PtyResult<(TerminalSessionBackend, ExitWaiter)>
where
    C: FnMut(&[u8]) + Clone + Send + 'static,
{
    if !force_pipe {
        match open_pty(options.clone(), on_chunk.clone()) {
            Ok(mut session) => {
                let waiter = session.wait_in_background()?;
                return Ok((TerminalSessionBackend::Native(session), waiter));
            }
            Err(PtyError::Unavailable(reason)) => maho_ext_api::diagnostic(&format!(
                "no pseudo terminal available, running the command on pipes: {reason}"
            )),
            Err(error) => return Err(error),
        }
    }
    let mut session = PipeFallbackSession::start(&options, on_chunk)?;
    let waiter = session.wait_in_background()?;
    Ok((TerminalSessionBackend::PipeFallback(session), waiter))
}

type DisposeListener = Box<dyn FnOnce() + Send>;

pub struct TerminalRuntimeSession {
    pub command: String,
    /// Upstream `startedAtMs`: wall-clock instant the child was spawned.
    pub started_at_ms: f64,
    /// The child's start instant as the OS reports it (`process_identity::read_os_started_at_ms`),
    /// read right after the spawn; `None` where the platform cannot say. The orphan reaper later
    /// reads the same kernel start for the pid, so `identity()` records it instead of the wall
    /// clock: a wall clock taken after a slow spawn would put a live, unchanged child outside the
    /// reaper's start tolerance.
    os_started_at_ms: Option<f64>,
    /// Upstream `argv`: the spawned program and its arguments.
    argv: Vec<String>,
    session: TerminalSessionBackend,
    kill_requested: Arc<AtomicBool>,
    #[cfg(test)]
    pub(crate) refuse_signals: bool,
    output: Arc<Mutex<OutputState>>,
    exit: ExitState,
    exit_thread: Option<std::thread::JoinHandle<()>>,
    exit_signal: tokio::sync::watch::Receiver<Option<Result<PtyExit, String>>>,
    exit_sender: tokio::sync::watch::Sender<Option<Result<PtyExit, String>>>,
    observers: Arc<Mutex<Vec<tokio::sync::mpsc::UnboundedSender<String>>>>,
    dispose_listeners: Mutex<(usize, Vec<(usize, DisposeListener)>)>,
    screen: Arc<Mutex<Option<crate::screen::TerminalScreen>>>,
    final_screen: Arc<Mutex<Option<TerminalScreenSnapshot>>>,
    redaction: Option<Redaction>,
}

impl TerminalRuntimeSession {
    pub fn start(command: &str, options: PtySessionOptions) -> Result<Self, RuntimeError> {
        Self::start_with_scrollback(command, options, crate::shared::DEFAULT_SCROLLBACK)
    }
    pub fn start_with_scrollback(
        command: &str,
        options: PtySessionOptions,
        scrollback: usize,
    ) -> Result<Self, RuntimeError> {
        Self::start_with_runtime_options(command, options, scrollback, false)
    }
    /// `new TerminalRuntimeSession(command, { ...options, scrollback, redactSecretsInOutput })`: with redaction on,
    /// decoded PTY text goes through a `SecretOutputRedactor` before the buffer, the screen and the output listeners
    /// see it; held text is published after 50 ms idle and the rest on exit.
    pub fn start_with_runtime_options(
        command: &str,
        options: PtySessionOptions,
        scrollback: usize,
        redact_secrets_in_output: bool,
    ) -> Result<Self, RuntimeError> {
        let argv = std::iter::once(options.command.clone())
            .chain(options.args.iter().cloned())
            .collect::<Vec<_>>();
        let output = Arc::new(Mutex::new(OutputState::default()));
        let sink = Arc::clone(&output);
        let observers: OutputObservers = Arc::new(Mutex::new(vec![]));
        let listeners = observers.clone();
        let screen = Arc::new(Mutex::new(Some(crate::screen::TerminalScreen::new(
            options.cols,
            options.rows,
            scrollback,
        ))));
        let projection = screen.clone();
        let redaction: Option<Redaction> = redact_secrets_in_output
            .then(|| Arc::new((Mutex::new(RedactionState::default()), Condvar::new())));
        if let Some(redaction) = &redaction {
            spawn_redaction_flusher(
                redaction.clone(),
                output.clone(),
                screen.clone(),
                observers.clone(),
            );
        }
        let chunk_redaction = redaction.clone();
        let terminal = Arc::clone(&output);
        let on_chunk = move |chunk: &[u8]| {
            if let Ok(mut state) = sink.lock() {
                ingest_chunk(
                    &mut state,
                    chunk,
                    chunk_redaction.as_ref(),
                    &projection,
                    &listeners,
                );
            }
        };
        let (session, waiter) = open_backend(
            options,
            on_chunk,
            should_use_pipe_fallback(std::env::var("SENPI_PTY_FORCE_PIPE").ok().as_deref()),
            |options, on_chunk| {
                let set_conpty = |conpty| {
                    terminal
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .conpty = conpty;
                };
                set_conpty(cfg!(windows).then(|| ConptyText::new(options.cols, options.rows)));
                let started = PtySession::start(options, on_chunk);
                if started.is_err() {
                    // The pipes that may follow carry what the program wrote.
                    set_conpty(None);
                }
                started
            },
        )?;
        let started_at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |elapsed| elapsed.as_secs_f64() * 1000.0);
        let os_started_at_ms = session
            .pid()
            .and_then(crate::process_identity::read_os_started_at_ms);
        let kill_requested = Arc::new(AtomicBool::new(false));
        let exit_kill_requested = Arc::clone(&kill_requested);
        let final_screen = Arc::new(Mutex::new(None));
        let exit: ExitState = Arc::new((Mutex::new(None), Condvar::new()));
        let settled = Arc::clone(&exit);
        let (exit_sender, exit_signal) = tokio::sync::watch::channel(None);
        let completion_sender = exit_sender.clone();
        let release_screen = screen.clone();
        let released_snapshot = final_screen.clone();
        let exit_redaction = redaction.clone();
        let exit_output = output.clone();
        let exit_listeners = observers.clone();
        let exit_thread = std::thread::spawn(move || {
            // session-exit.ts `normalizeTerminalExit`: any requested kill (SIGTERM included) marks the exit cancelled.
            let result = match waiter.join() {
                Ok(Ok(mut exit)) => {
                    exit.cancelled |= exit_kill_requested.load(Ordering::SeqCst);
                    Ok(exit)
                }
                Ok(Err(_)) if exit_kill_requested.load(Ordering::SeqCst) => Ok(PtyExit {
                    exit_code: None,
                    cancelled: true,
                    timed_out: false,
                }),
                Ok(Err(e)) => Err(e.to_string()),
                Err(_) if exit_kill_requested.load(Ordering::SeqCst) => Ok(PtyExit {
                    exit_code: None,
                    cancelled: true,
                    timed_out: false,
                }),
                Err(_) => Err("terminal exit waiter panicked".to_owned()),
            };
            // onExit: stop the idle timer and publish what the redactor still holds (`push(decode()) + finish()`).
            if let Some(redaction) = &exit_redaction
                && let Ok(mut state) = exit_output.lock()
            {
                finish_redaction(&mut state, redaction, &release_screen, &exit_listeners);
            }
            if let Ok(mut guard) = release_screen.lock()
                && let Some(mut parser) = guard.take()
            {
                let mut snapshot = parser.snapshot();
                snapshot.scrollback.clear();
                if let Ok(mut final_guard) = released_snapshot.lock() {
                    *final_guard = Some(snapshot);
                }
            }
            settle_exit(&settled, &completion_sender, result);
        });
        Ok(Self {
            command: command.to_owned(),
            started_at_ms,
            os_started_at_ms,
            argv,
            session,
            kill_requested,
            #[cfg(test)]
            refuse_signals: false,
            output,
            exit,
            exit_thread: Some(exit_thread),
            exit_signal,
            exit_sender,
            observers,
            dispose_listeners: Mutex::new((0, Vec::new())),
            screen,
            final_screen,
            redaction,
        })
    }

    /// The pid of the PTY's process (the session's group leader on Unix).
    pub fn pid(&self) -> Option<u32> {
        self.session.pid()
    }

    /// The process group the session's signals target: the PTY's group on the native backend,
    /// the child's own group on the pipe fallback (spawned with `process_group(0)` on Unix).
    pub fn process_group(&self) -> Option<u32> {
        match &self.session {
            TerminalSessionBackend::Native(session) => session.process_group(),
            #[cfg(unix)]
            TerminalSessionBackend::PipeFallback(session) => Some(session.pid()),
            #[cfg(not(unix))]
            TerminalSessionBackend::PipeFallback(_) => None,
        }
    }

    /// Upstream `identity()`: the spawned child as a later process can recognise it (pid, group,
    /// start instant, boot instant, argv); `None` when the backend exposes no pid. The start
    /// instant is the OS's own where the platform reports one, else the wall clock read after the
    /// spawn (see `os_started_at_ms`).
    pub fn identity(&self) -> Option<crate::process_identity::ChildProcessIdentity> {
        Some(crate::process_identity::ChildProcessIdentity {
            pid: self.pid()?,
            process_group_id: self.process_group(),
            started_at_ms: self.os_started_at_ms.unwrap_or(self.started_at_ms),
            boot_at_ms: crate::process_identity::process_boot_at_ms(None),
            argv: self.argv.clone(),
        })
    }

    pub fn backend(&self) -> &'static str {
        match self.session {
            TerminalSessionBackend::Native(_) => "native",
            TerminalSessionBackend::PipeFallback(_) => "pipe-fallback",
        }
    }
    pub fn subscribe_exit(&self) -> tokio::sync::watch::Receiver<Option<Result<PtyExit, String>>> {
        self.exit_signal.clone()
    }
    pub fn completion_handle(&self) -> TerminalCompletionHandle {
        TerminalCompletionHandle {
            exit: self.exit_signal.clone(),
            output: Arc::clone(&self.output),
        }
    }
    /// Called once when the wrapper is disposed (registry eviction or teardown). Returns a token
    /// that can be passed to `remove_dispose_listener`.
    pub fn on_dispose(&self, listener: impl FnOnce() + Send + 'static) -> usize {
        let mut guard = self
            .dispose_listeners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.0 += 1;
        let id = guard.0;
        guard.1.push((id, Box::new(listener)));
        id
    }
    pub fn remove_dispose_listener(&self, id: usize) {
        let mut guard = self
            .dispose_listeners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.1.retain(|(entry_id, _)| *entry_id != id);
    }
    fn fire_dispose_listeners(&self) {
        let listeners = {
            let mut guard = self
                .dispose_listeners
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::take(&mut guard.1)
        };
        for (_, listener) in listeners {
            listener();
        }
    }
    pub fn subscribe_output(
        &self,
    ) -> Result<(String, tokio::sync::mpsc::UnboundedReceiver<String>), RuntimeError> {
        let state = self.output.lock().map_err(|_| RuntimeError::Poisoned)?;
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        self.observers
            .lock()
            .map_err(|_| RuntimeError::Poisoned)?
            .push(sender);
        Ok((lossy_utf16(state.buffer.iter().copied()), receiver))
    }
    pub fn subscribe_output_guarded(
        &self,
    ) -> Result<
        (
            String,
            tokio::sync::mpsc::UnboundedReceiver<String>,
            OutputObserverGuard,
        ),
        RuntimeError,
    > {
        let state = self.output.lock().map_err(|_| RuntimeError::Poisoned)?;
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        self.observers
            .lock()
            .map_err(|_| RuntimeError::Poisoned)?
            .push(sender.clone());
        Ok((
            lossy_utf16(state.buffer.iter().copied()),
            receiver,
            OutputObserverGuard {
                observers: self.observers.clone(),
                sender,
            },
        ))
    }
    pub fn exited(&self) -> Result<bool, RuntimeError> {
        Ok(self
            .exit
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some())
    }
    pub fn exit_result(&self) -> Result<Option<PtyExit>, RuntimeError> {
        let state = self
            .exit
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state
            .as_ref()
            .map(|result| {
                result
                    .clone()
                    .map_err(|error| RuntimeError::Pty(std::io::Error::other(error).into()))
            })
            .transpose()
    }
    pub fn wait(&self, timeout: Duration) -> Result<PtyExit, RuntimeError> {
        let (lock, signal) = &*self.exit;
        let state = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (state, _) = signal
            .wait_timeout_while(state, timeout, |state| state.is_none())
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state
            .as_ref()
            .ok_or(RuntimeError::WaitTimeout)?
            .clone()
            .map_err(|error| RuntimeError::Pty(std::io::Error::other(error).into()))
    }
    pub fn total_chars(&self) -> Result<usize, RuntimeError> {
        let state = self.output.lock().map_err(|_| RuntimeError::Poisoned)?;
        Ok(state.dropped_chars + state.buffer.len())
    }
    pub fn read_delta(&self) -> Result<DeltaRead, RuntimeError> {
        Ok(self
            .output
            .lock()
            .map_err(|_| RuntimeError::Poisoned)?
            .read_delta())
    }
    pub fn tail_output(&self, units: usize) -> Result<(String, bool), RuntimeError> {
        Ok(self
            .output
            .lock()
            .map_err(|_| RuntimeError::Poisoned)?
            .tail(units))
    }
    pub fn full_output(&self) -> Result<String, RuntimeError> {
        Ok(lossy_utf16(
            self.output
                .lock()
                .map_err(|_| RuntimeError::Poisoned)?
                .buffer
                .iter()
                .copied(),
        ))
    }
    pub fn write(&mut self, bytes: &[u8]) -> Result<(), RuntimeError> {
        match &mut self.session {
            TerminalSessionBackend::Native(session) => session.write(bytes)?,
            TerminalSessionBackend::PipeFallback(session) => session.write(bytes)?,
        }
        Ok(())
    }
    pub fn snapshot(&self) -> Result<TerminalScreenSnapshot, RuntimeError> {
        let mut parser = self.screen.lock().map_err(|_| RuntimeError::Poisoned)?;
        if let Some(parser) = parser.as_mut() {
            return Ok(parser.snapshot());
        }
        Ok(self
            .final_screen
            .lock()
            .map_err(|_| RuntimeError::Poisoned)?
            .clone()
            .unwrap_or(TerminalScreenSnapshot {
                cols: 0,
                rows: 0,
                visible_grid: vec![],
                scrollback: vec![],
                cursor: (0, 0),
            }))
    }
    pub fn resize(&self, cols: u16, rows: u16) -> Result<(), RuntimeError> {
        // The PTY resize is best-effort and meaningless once the process is gone. The pipe fallback
        // rejects the resize with a note but the screen projection still resizes.
        let session_resize = if self.exited()? {
            Ok(())
        } else {
            match &self.session {
                TerminalSessionBackend::Native(session) => session.resize(cols, rows),
                TerminalSessionBackend::PipeFallback(session) => session.resize(cols, rows),
            }
        };
        if session_resize.is_ok()
            && let Some(conpty) = &mut self
                .output
                .lock()
                .map_err(|_| RuntimeError::Poisoned)?
                .conpty
        {
            conpty.resize(cols, rows);
        }
        // runtime-session.ts `resizeScreen`: the screen replays its own operation history at the new
        // geometry (pi-pty screen.ts), independent of the log buffer and its read cursor.
        if let Some(screen) = self
            .screen
            .lock()
            .map_err(|_| RuntimeError::Poisoned)?
            .as_mut()
        {
            screen.resize(cols, rows);
        }
        session_resize?;
        Ok(())
    }
    /// Whether the session ended while a detached process still had its terminal open; that process
    /// was not killed. Pipes are waited for until they close, so nothing can still hold them.
    pub fn terminal_held(&self) -> bool {
        match &self.session {
            TerminalSessionBackend::Native(session) => session.terminal_held(),
            TerminalSessionBackend::PipeFallback(_) => false,
        }
    }
    /// What a kill of this session left, or may have left, running.
    pub fn leftover(&self) -> Option<Leftover> {
        let may_have_missed = match &self.session {
            TerminalSessionBackend::Native(session) => session.kill_may_have_missed(),
            TerminalSessionBackend::PipeFallback(session) => session.kill_may_have_missed(),
        };
        if may_have_missed {
            Some(Leftover::Unknown)
        } else {
            self.terminal_held().then_some(Leftover::HoldsTerminal)
        }
    }
    /// session.ts `stop()`: the default SIGTERM (registry-session.ts `DEFAULT_SIGNAL`), letting the
    /// process tree clean up before a caller escalates to `kill`. Windows has no such request, so there
    /// this already is a forced kill.
    pub fn stop(&mut self) -> Result<(), RuntimeError> {
        self.signal("SIGTERM")
    }
    pub fn kill(&mut self) -> Result<(), RuntimeError> {
        self.signal("SIGKILL")
    }
    fn signal(&mut self, signal: &str) -> Result<(), RuntimeError> {
        #[cfg(test)]
        if self.refuse_signals {
            return Err(PtyError::Failed("refused".to_owned()).into());
        }
        self.kill_requested.store(true, Ordering::SeqCst);
        let result = match &mut self.session {
            TerminalSessionBackend::Native(session) if signal == "SIGKILL" => session.kill(),
            TerminalSessionBackend::Native(session) => session.signal(signal),
            TerminalSessionBackend::PipeFallback(session) => session.kill(signal),
        };
        Ok(signal_outcome(result, self.exited()?)?)
    }
    pub fn dispose(mut self) -> Result<(), RuntimeError> {
        let cleanup = if !self.exited()? { self.kill() } else { Ok(()) };
        // Only join a settled waiter: a descendant still holding the terminal keeps the waiter for
        // seconds, and disposal must not hang on it (upstream dispose never waits).
        self.settle_cancelled();
        cleanup?;
        if self
            .exit_thread
            .as_ref()
            .is_some_and(std::thread::JoinHandle::is_finished)
            && let Some(thread) = self.exit_thread.take()
        {
            thread.join().map_err(|_| RuntimeError::WaiterPanicked)?;
        }
        self.fire_dispose_listeners();
        Ok(())
    }
    pub(crate) fn settle_cancelled(&self) {
        settle_exit(
            &self.exit,
            &self.exit_sender,
            Ok(PtyExit {
                exit_code: None,
                cancelled: true,
                timed_out: false,
            }),
        );
    }
}

impl Drop for TerminalRuntimeSession {
    fn drop(&mut self) {
        // dispose(): clear the idle timer so the flusher thread ends with the session.
        stop_redaction(self.redaction.as_ref());
        match self.exited() {
            Ok(false) => {
                if let Err(error) = self.kill() {
                    maho_ext_api::diagnostic(&format!("terminal cleanup failed: {error}"));
                }
            }
            Ok(true) => {}
            Err(error) => {
                maho_ext_api::diagnostic(&format!("terminal cleanup state failed: {error}"))
            }
        }
        self.settle_cancelled();
        self.fire_dispose_listeners();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use crate::orphan_reaper::{
        KillTreeOptions, OWNER_START_TOLERANCE_MS, OwnerProbes, OwnerVerdict, ReapAction,
        ReapResult, Signal, confirm_owner, reap_before_respawn,
    };
    #[test]
    fn a_denied_kill_is_reported_as_failed() {
        for denied in [
            "Access is denied. (os error 5)",
            "Operation not permitted (os error 1)",
        ] {
            let denied = Err(PtyError::Failed(denied.to_owned()));
            assert_eq!(signal_outcome(denied.clone(), false), denied);
            assert_eq!(signal_outcome(denied, true), Ok(()));
        }
        assert_eq!(signal_outcome(Err(PtyError::Closed), false), Ok(()));
        assert_eq!(signal_outcome(Ok(()), false), Ok(()));
    }
    #[test]
    fn only_a_missing_pty_moves_the_command_to_pipes() {
        let output = Arc::new(Mutex::new(Vec::new()));
        let sink = output.clone();
        let on_chunk = move |chunk: &[u8]| sink.lock().unwrap().extend_from_slice(chunk);
        let (backend, waiter) = open_backend(
            crate::shared::test_sh_options("printf still-runs"),
            on_chunk.clone(),
            false,
            |_, _| Err(PtyError::Unavailable("no pty".to_owned())),
        )
        .unwrap_or_else(|error| panic!("{error}"));
        assert!(matches!(backend, TerminalSessionBackend::PipeFallback(_)));
        assert_eq!(waiter.join().unwrap().unwrap().exit_code, Some(0));
        assert_eq!(*output.lock().unwrap(), b"still-runs");

        // The pipes could start this command: its success would prove a second attempt.
        let refused = open_backend(
            crate::shared::test_sh_options("printf again"),
            on_chunk,
            false,
            |_, _| Err(PtyError::Failed("cannot start".to_owned())),
        );
        assert_eq!(
            refused.err(),
            Some(PtyError::Failed("cannot start".to_owned()))
        );
        assert_eq!(*output.lock().unwrap(), b"still-runs");
        let missing = open_backend(
            PtySessionOptions::new("/nonexistent/maho-program"),
            |_: &[u8]| {},
            false,
            PtySession::start,
        );
        assert!(matches!(missing.err(), Some(PtyError::Failed(_))));
    }
    #[tokio::test]
    async fn poisoned_exit_settles_both_notification_surfaces_once() {
        let mut runtime =
            TerminalRuntimeSession::start("read", crate::shared::test_sh_options("read value"))
                .unwrap();
        let mut exit = runtime.subscribe_exit();
        let state = runtime.exit.clone();
        assert!(
            std::thread::spawn(move || {
                let _guard = state.0.lock().unwrap();
                panic!("poison exit state");
            })
            .join()
            .is_err()
        );
        runtime.write(b"done\n").unwrap();
        let settled = tokio::time::timeout(Duration::from_secs(5), exit.wait_for(Option::is_some))
            .await
            .unwrap()
            .unwrap()
            .clone()
            .unwrap()
            .unwrap();
        assert_eq!(settled.exit_code, Some(0));
        assert_eq!(runtime.wait(Duration::ZERO).unwrap(), settled);
        runtime.settle_cancelled();
        assert!(!exit.has_changed().unwrap());
        assert_eq!(runtime.exit_result().unwrap(), Some(settled));
        runtime.dispose().unwrap();
    }
    #[tokio::test]
    async fn disposal_releases_subscribed_waiters_once() {
        let runtime =
            TerminalRuntimeSession::start("read", crate::shared::test_sh_options("read value"))
                .unwrap();
        let mut exit = runtime.subscribe_exit();
        runtime.dispose().unwrap();
        let settled = tokio::time::timeout(Duration::from_secs(5), exit.wait_for(Option::is_some))
            .await
            .unwrap()
            .unwrap()
            .clone()
            .unwrap()
            .unwrap();
        assert!(settled.cancelled);
        assert!(!exit.has_changed().unwrap_or(false));
    }
    #[tokio::test]
    async fn cancellation_cannot_be_overwritten_by_late_reaping() {
        let exit: ExitState = Arc::new((Mutex::new(None), Condvar::new()));
        let (sender, mut receiver) = tokio::sync::watch::channel(None);
        let cancelled = Ok(PtyExit {
            exit_code: None,
            cancelled: true,
            timed_out: false,
        });
        settle_exit(&exit, &sender, cancelled.clone());
        tokio::time::timeout(Duration::from_secs(5), receiver.wait_for(Option::is_some))
            .await
            .unwrap()
            .unwrap();
        settle_exit(
            &exit,
            &sender,
            Ok(PtyExit {
                exit_code: Some(0),
                cancelled: false,
                timed_out: false,
            }),
        );
        assert_eq!(*receiver.borrow(), Some(cancelled));
        assert!(!receiver.has_changed().unwrap());
    }
    #[tokio::test]
    async fn resize_preserves_screen_history_even_when_log_buffer_is_empty()
    -> Result<(), RuntimeError> {
        let mut runtime = TerminalRuntimeSession::start(
            "resize",
            crate::shared::test_sh_options(
                "stty -echo; read start; printf 'screen-kept'; read end",
            ),
        )?;
        let (_, mut output) = runtime.subscribe_output()?;
        runtime.write(b"begin\n")?;
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut observed = String::new();
            while !observed.contains("screen-kept") {
                observed.push_str(&output.recv().await.unwrap());
            }
        })
        .await
        .unwrap();
        runtime.output.lock().unwrap().buffer.clear();
        runtime.resize(100, 30)?;
        assert!(
            runtime
                .snapshot()?
                .visible_grid
                .iter()
                .any(|line| line.contains("screen-kept"))
        );
        runtime.dispose()
    }
    #[test]
    fn snapshot_exposes_scrollback_and_restores_visible_view() -> Result<(), RuntimeError> {
        let runtime = TerminalRuntimeSession::start(
            "screen",
            crate::shared::test_sh_options("stty -echo; printf 'one\r\ntwo\r\nthree'").size(20, 2),
        )?;
        runtime.wait(Duration::from_secs(5))?;
        let snapshot = runtime.snapshot()?;
        assert!(snapshot.scrollback.is_empty());
        assert_eq!(snapshot.visible_grid, ["two", "three"]);
        assert_eq!(runtime.snapshot()?, snapshot);
        runtime.dispose()
    }

    #[test]
    fn resize_updates_geometry_and_retains_prior_screen_content() -> Result<(), RuntimeError> {
        let runtime = TerminalRuntimeSession::start(
            "screen",
            crate::shared::test_sh_options("stty -echo; printf 'one\r\ntwo\r\nthree'").size(20, 2),
        )?;
        runtime.wait(Duration::from_secs(5))?;
        let before = runtime.snapshot()?;
        runtime.resize(40, 6)?;
        let after = runtime.snapshot()?;
        assert_eq!(after, before);
        assert!(runtime.full_output()?.contains("one"));
        runtime.dispose()
    }

    #[test]
    fn resize_preserves_operation_history_at_the_new_geometry() -> Result<(), RuntimeError> {
        let runtime = TerminalRuntimeSession::start(
            "wrap",
            crate::shared::test_sh_options(
                "stty -echo; printf 'AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA'",
            )
            .size(20, 10),
        )?;
        runtime.wait(Duration::from_secs(5))?;
        let before = runtime.snapshot()?;
        assert_eq!(before.cols, 20);
        assert!(
            before
                .visible_grid
                .iter()
                .filter(|line| line.contains('A'))
                .count()
                >= 3
        );
        runtime.resize(60, 10)?;
        let after = runtime.snapshot()?;
        assert_eq!(after, before);
        runtime.dispose()
    }

    #[test]
    fn exited_session_retains_final_screen_without_scrollback() -> Result<(), RuntimeError> {
        let runtime = TerminalRuntimeSession::start(
            "screen",
            crate::shared::test_sh_options("stty -echo; printf 'one\\r\\ntwo\\r\\nthree'")
                .size(20, 2),
        )?;
        runtime.wait(Duration::from_secs(5))?;
        let snapshot = runtime.snapshot()?;
        assert!(snapshot.scrollback.is_empty());
        assert!(
            snapshot
                .visible_grid
                .iter()
                .any(|line| line.contains("three"))
        );
        assert_eq!(runtime.snapshot()?, snapshot);
        runtime.dispose()
    }

    #[test]
    fn redaction_off_keeps_secret_output_verbatim() -> Result<(), RuntimeError> {
        let runtime = TerminalRuntimeSession::start_with_runtime_options(
            "printf",
            crate::shared::test_sh_options("stty -echo; printf 'API_KEY=synthetic123\\n'")
                .timeout(Duration::from_secs(5)),
            crate::shared::DEFAULT_SCROLLBACK,
            false,
        )?;
        runtime.wait(Duration::from_secs(10))?;
        assert!(runtime.full_output()?.contains("API_KEY=synthetic123"));
        runtime.dispose()
    }

    #[test]
    fn redaction_hides_a_secret_in_retained_and_observed_output() -> Result<(), RuntimeError> {
        let runtime = TerminalRuntimeSession::start_with_runtime_options(
            "printf",
            crate::shared::test_sh_options(
                "stty -echo; read go; printf 'API_KEY=synthetic123 done\\n'",
            ),
            crate::shared::DEFAULT_SCROLLBACK,
            true,
        )?;
        let (history, mut observed) = runtime.subscribe_output()?;
        assert!(history.is_empty());
        let mut writer = runtime;
        writer.write(b"go\n")?;
        writer.wait(Duration::from_secs(10))?;
        let output = writer.full_output()?;
        assert!(!output.contains("synthetic123"), "{output:?}");
        assert!(output.contains("API_KEY=<redacted> done"), "{output:?}");
        let mut seen = String::new();
        while let Ok(text) = observed.try_recv() {
            seen.push_str(&text);
        }
        assert!(!seen.contains("synthetic123"), "{seen:?}");
        assert!(seen.contains("<redacted>"), "{seen:?}");
        writer.dispose()
    }

    #[tokio::test]
    async fn redaction_publishes_an_idle_prompt_without_waiting_for_exit()
    -> Result<(), RuntimeError> {
        let runtime = TerminalRuntimeSession::start_with_runtime_options(
            "prompt",
            crate::shared::test_sh_options("stty -echo; printf 'Enter name'; read value"),
            crate::shared::DEFAULT_SCROLLBACK,
            true,
        )?;
        let (history, mut observed) = runtime.subscribe_output()?;
        let seen = tokio::time::timeout(Duration::from_secs(5), async {
            let mut seen = history;
            while !seen.contains("Enter name") {
                let Some(text) = observed.recv().await else {
                    break;
                };
                seen.push_str(&text);
            }
            seen
        })
        .await
        .expect("idle prompt published");
        assert!(seen.contains("Enter name"), "{seen:?}");
        assert!(!runtime.exited()?);
        runtime.dispose()
    }

    #[test]
    fn split_utf8_and_delta_cursor() {
        let mut state = OutputState::default();
        state.ingest(&[0xe2, 0x82]);
        assert!(state.read_delta().text.is_empty());
        state.ingest(&[0xac, b'\n']);
        assert_eq!(
            state.read_delta(),
            DeltaRead {
                text: "\u{20ac}\n".to_owned(),
                dropped_chars: 0
            }
        );
        assert!(state.read_delta().text.is_empty());
    }

    #[test]
    fn conpty_moves_reach_the_log_as_text_and_the_screen_as_they_are() {
        let mut state = OutputState {
            conpty: Some(ConptyText::new(20, 5)),
            ..OutputState::default()
        };
        let screen = Mutex::new(Some(crate::screen::TerminalScreen::new(20, 5, 10)));
        let (sender, mut observed) = tokio::sync::mpsc::unbounded_channel();
        let listeners: OutputObservers = Arc::new(Mutex::new(vec![sender]));
        let mut deltas = Vec::new();
        for chunk in ["first\x1b[3", ";3Hthird\r\n", "\x1b[1;1HFIRST"] {
            deliver(&mut state, chunk.to_owned(), &screen, &listeners);
            deltas.push(state.read_delta().text);
        }
        assert_eq!(deltas, ["first", "\r\n\r\n  third\r\n", "\x1b[3AFIRST"]);
        let mut published = String::new();
        while let Ok(text) = observed.try_recv() {
            published.push_str(&text);
        }
        assert_eq!(published, deltas.concat());
        assert_eq!(
            crate::output_format::lay_out(&published),
            "FIRST\n\n  third\n"
        );
        let mut screen = screen.lock().unwrap();
        assert_eq!(
            screen.as_mut().unwrap().snapshot().visible_grid,
            ["FIRST", "", "  third", "", ""]
        );
    }

    #[test]
    fn a_terminal_command_keeps_its_empty_lines_and_spaces() -> Result<(), RuntimeError> {
        let runtime = TerminalRuntimeSession::start(
            "text",
            crate::shared::test_sh_options("printf 'one\\n\\n\\n    two   three\\nend\\n'")
                .size(80, 24),
        )?;
        runtime.wait(Duration::from_secs(30))?;
        assert_eq!(
            crate::output_format::format_terminal_tool_output(&runtime.full_output()?).text,
            "one\n\n\n    two   three\nend"
        );
        runtime.dispose()
    }

    #[test]
    fn retained_output_cap_reports_dropped_units() {
        let mut state = OutputState::default();
        state.ingest(&vec![b'x'; MAX_SESSION_OUTPUT_CHARS + 10]);
        let delta = state.read_delta();
        assert_eq!(delta.dropped_chars, 10);
        assert_eq!(delta.text.len(), MAX_SESSION_OUTPUT_CHARS);
        assert!(state.read_delta().text.is_empty());
    }

    #[test]
    fn real_pty_output_exit_and_delta_are_observable() -> Result<(), RuntimeError> {
        let runtime = TerminalRuntimeSession::start(
            "printf ready",
            crate::shared::test_sh_options("stty -echo; printf 'ready\\n'")
                .timeout(Duration::from_secs(5)),
        )?;
        assert_eq!(runtime.wait(Duration::from_secs(10))?.exit_code, Some(0));
        assert!(runtime.exited()?);
        assert_eq!(runtime.full_output()?, "ready\r\n");
        assert_eq!(runtime.read_delta()?.text, "ready\r\n");
        assert!(runtime.read_delta()?.text.is_empty());
        runtime.dispose()
    }

    #[test]
    fn tail_cuts_at_line_start_unless_osc_spans_the_cut() {
        let mut state = OutputState::default();
        state.ingest(b"aaaa\nbbbb\ncccc");
        assert_eq!(state.tail(7), ("cccc".to_owned(), false));
        assert_eq!(state.tail(100), ("aaaa\nbbbb\ncccc".to_owned(), true));
        let mut open = OutputState::default();
        open.ingest(b"x\n\x1b]0;t\ncccc\x07");
        assert!(open.tail(6).1);
    }

    #[tokio::test]
    async fn atomic_subscription_covers_history_and_future_without_cursor_interference()
    -> Result<(), RuntimeError> {
        let mut runtime = TerminalRuntimeSession::start(
            "read input",
            crate::shared::test_sh_options(
                "stty -echo; printf 'ready\\n'; read value; printf '%s\\n' \"$value\"",
            )
            .timeout(Duration::from_secs(5)),
        )?;
        let (mut output, mut receiver) = runtime.subscribe_output()?;
        tokio::time::timeout(Duration::from_secs(5), async {
            while !output.contains("ready\r\n") {
                output.push_str(&receiver.recv().await.expect("output sender"));
            }
        })
        .await
        .map_err(|_| RuntimeError::WaitTimeout)?;
        runtime.write(b"next\n")?;
        tokio::time::timeout(Duration::from_secs(5), async {
            while !output.contains("next\r\n") {
                output.push_str(&receiver.recv().await.expect("output sender"));
            }
        })
        .await
        .map_err(|_| RuntimeError::WaitTimeout)?;
        runtime.wait(Duration::from_secs(5))?;
        assert_eq!(output, "ready\r\nnext\r\n");
        assert_eq!(runtime.read_delta()?.text, output);
        runtime.dispose()
    }

    /// runtime-session.ts `identity()`: the pid, its process group, the spawn instant, the boot
    /// instant and the argv a later process recognises the child by.
    #[cfg(unix)]
    #[test]
    fn identity_names_the_spawned_child() -> Result<(), RuntimeError> {
        let before = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |elapsed| elapsed.as_secs_f64() * 1000.0);
        let options = crate::shared::test_sh_options("read value");
        let expected_argv = std::iter::once(options.command.clone())
            .chain(options.args.iter().cloned())
            .collect::<Vec<_>>();
        let runtime = TerminalRuntimeSession::start("read value", options)?;
        let identity = runtime.identity().expect("a spawned child has a pid");
        assert_eq!(Some(identity.pid), runtime.pid());
        assert!(identity.process_group_id.is_some_and(|group| group > 0));
        // The OS's own start instant where the platform reports one (Linux's is floored to the
        // `btime` second, so it may precede `before`), else the wall clock read after the spawn.
        match crate::process_identity::read_os_started_at_ms(identity.pid) {
            Some(os_started_at_ms) => assert_eq!(identity.started_at_ms, os_started_at_ms),
            None => assert!(identity.started_at_ms >= before),
        }
        assert_eq!(
            identity.boot_at_ms,
            crate::process_identity::process_boot_at_ms(None)
        );
        assert_eq!(identity.argv, expected_argv);
        runtime.dispose()
    }

    /// A `sh -c` child that has printed `ready`: it is past exec, so the kernel reports its final
    /// command line. The output is the event awaited; nothing polls or sleeps.
    #[cfg(target_os = "linux")]
    async fn running_child() -> Result<TerminalRuntimeSession, RuntimeError> {
        let runtime = TerminalRuntimeSession::start(
            "printf ready; read value",
            crate::shared::test_sh_options("printf ready; read value"),
        )?;
        let (mut seen, mut output) = runtime.subscribe_output()?;
        tokio::time::timeout(Duration::from_secs(30), async {
            while !seen.contains("ready") {
                let Some(text) = output.recv().await else {
                    break;
                };
                seen.push_str(&text);
            }
        })
        .await
        .map_err(|_| RuntimeError::WaitTimeout)?;
        assert!(seen.contains("ready"), "the child exited early: {seen:?}");
        Ok(runtime)
    }

    /// A spawn that stalls (a machine under load) must not make a live, unchanged child look like
    /// another process to the orphan reaper. The identity carries the OS's own start instant, so
    /// the wall clock read after `spawn` returned does not matter; recorded from that wall clock,
    /// the start landed outside the reaper's tolerance and the watcher was reported unverified
    /// instead of stopped.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_slow_spawn_does_not_move_the_identity_start_outside_the_reapers_tolerance()
    -> Result<(), RuntimeError> {
        let mut runtime = running_child().await?;
        // The wall clock was read ten seconds after the child started.
        runtime.started_at_ms += 10_000.0;
        let identity = runtime.identity().expect("a spawned child has a pid");
        assert_eq!(
            confirm_owner(&identity, None, &OwnerProbes::default()).await,
            OwnerVerdict::Confirmed
        );
        runtime.dispose()
    }

    /// The start instant still tells processes apart: a pid whose process started at another time
    /// than the recorded one belongs to something else now, and the reaper signals nothing.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_pid_whose_process_started_at_another_time_is_never_signalled()
    -> Result<(), RuntimeError> {
        let runtime = running_child().await?;
        let identity = runtime.identity().expect("a spawned child has a pid");
        let signals = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&signals);
        let kill = KillTreeOptions {
            kill: Some(Box::new(move |target: i64, signal: Signal| {
                log.lock().unwrap().push((target, signal));
                Ok(())
            })),
            ..Default::default()
        };
        // Just past the tolerance either way, and an hour off: the recorded process is not the
        // one that wears this pid now.
        for shift_ms in [
            OWNER_START_TOLERANCE_MS + 1.0,
            -(OWNER_START_TOLERANCE_MS + 1.0),
            3_600_000.0,
        ] {
            let mut recorded = identity.clone();
            recorded.started_at_ms += shift_ms;
            let result =
                reap_before_respawn(&recorded, "mon_REUSEDPID", &OwnerProbes::default(), &kill)
                    .await
                    .unwrap();
            assert_eq!(
                result,
                ReapResult {
                    action: ReapAction::None,
                    reason: Some(format!(
                        "previous watcher pid {} unverifiable",
                        identity.pid
                    )),
                },
                "recorded start shifted by {shift_ms} ms"
            );
        }
        assert!(signals.lock().unwrap().is_empty());
        runtime.dispose()
    }

    #[tokio::test]
    async fn disposed_output_observer_stops_receiving_after_history_drain()
    -> Result<(), RuntimeError> {
        let mut runtime = TerminalRuntimeSession::start(
            "read input",
            crate::shared::test_sh_options(
                "stty -echo; printf 'ready\\n'; read value; printf '%s\\n' \"$value\"",
            )
            .timeout(Duration::from_secs(5)),
        )?;
        let (mut output, mut receiver, guard) = runtime.subscribe_output_guarded()?;
        tokio::time::timeout(Duration::from_secs(5), async {
            while !output.contains("ready\r\n") {
                output.push_str(&receiver.recv().await.expect("output sender"));
            }
        })
        .await
        .map_err(|_| RuntimeError::WaitTimeout)?;
        while receiver.try_recv().is_ok() {}
        assert!(guard.dispose());
        runtime.write(b"next\n")?;
        runtime.wait(Duration::from_secs(5))?;
        assert!(receiver.try_recv().is_err());
        runtime.dispose()
    }

    /// The runtime's output pipeline without a PTY (upstream `vi.mock("@earendil-works/pi-pty")`):
    /// `emit` is one `onData` chunk, `idle` is the 50 ms idle timer firing (fake timers), and
    /// `finish` is `onExit`.
    struct SyntheticRuntime {
        state: OutputState,
        redaction: Option<Redaction>,
        screen: Mutex<Option<crate::screen::TerminalScreen>>,
        listeners: OutputObservers,
        observed: tokio::sync::mpsc::UnboundedReceiver<String>,
    }
    impl SyntheticRuntime {
        fn new(redact: bool) -> Self {
            let (sender, observed) = tokio::sync::mpsc::unbounded_channel();
            Self {
                state: OutputState::default(),
                redaction: redact
                    .then(|| Arc::new((Mutex::new(RedactionState::default()), Condvar::new()))),
                screen: Mutex::new(Some(crate::screen::TerminalScreen::new(120, 40, 0))),
                listeners: Arc::new(Mutex::new(vec![sender])),
                observed,
            }
        }
        fn emit(&mut self, text: &str) {
            ingest_chunk(
                &mut self.state,
                text.as_bytes(),
                self.redaction.as_ref(),
                &self.screen,
                &self.listeners,
            );
        }
        /// The idle timer fires: publish what `flushIdle` releases (only when output is pending).
        fn idle(&mut self) {
            let Some(redaction) = &self.redaction else {
                return;
            };
            let text = {
                let mut guard = redaction.0.lock().unwrap();
                if !guard.pending || guard.done {
                    return;
                }
                guard.pending = false;
                guard.redactor.flush_idle()
            };
            deliver(&mut self.state, text, &self.screen, &self.listeners);
        }
        fn finish(&mut self) {
            if let Some(redaction) = self.redaction.clone() {
                finish_redaction(&mut self.state, &redaction, &self.screen, &self.listeners);
            }
        }
        /// No idle timer remains armed (upstream `vi.getTimerCount() === 0`).
        fn timer_idle(&self) -> bool {
            self.redaction.as_ref().is_none_or(|redaction| {
                let guard = redaction.0.lock().unwrap();
                guard.done || !guard.pending
            })
        }
        fn full_output(&self) -> String {
            lossy_utf16(self.state.buffer.iter().copied())
        }
        fn observed(&mut self) -> String {
            let mut seen = String::new();
            while let Ok(text) = self.observed.try_recv() {
                seen.push_str(&text);
            }
            seen
        }
        fn screen_text(&self) -> String {
            let mut screen = self.screen.lock().unwrap();
            screen
                .as_mut()
                .unwrap()
                .snapshot()
                .visible_grid
                .join("\n")
                .trim_end()
                .to_owned()
        }
    }

    /// senpi `bash-redaction-fixtures.ts` `secretOutputCases`: synthetic credentials assembled at runtime.
    fn secret_output_cases() -> Vec<(String, String, String)> {
        // base64url without padding of '{"alg":"HS256"}' and '{"sub":"test"}'.
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ0ZXN0In0.signature123".to_owned();
        let mut cases: Vec<(String, String, String)> = [
            "gh|p_",
            "gh|o_",
            "gh|s_",
            "github|_pat_",
            "xo|x|a|-",
            "xo|x|b|-",
            "xo|x|p|-",
            "xo|x|o|-",
            "xo|x|r|-",
            "xo|x|s|-",
            "s|k-",
            "s|k-ant-",
            "s|k-proj-",
        ]
        .into_iter()
        .enumerate()
        .map(|(index, parts)| {
            (
                format!("prefix {index}"),
                format!("{}{}", parts.replace('|', ""), "synthetic123".repeat(4)),
                "<redacted>".to_owned(),
            )
        })
        .collect();
        cases.push((
            "AWS".into(),
            format!("AK{}{}", "IA", "A1".repeat(8)),
            "<redacted>".into(),
        ));
        cases.push((
            "Google".into(),
            format!("AI{}{}", "za", "a".repeat(35)),
            "<redacted>".into(),
        ));
        cases.push(("JWT".into(), jwt, "<redacted>".into()));
        cases.push((
            "PEM".into(),
            // base64 of "synthetic key material".
            "-----BEGIN RSA PRIVATE KEY-----\nc3ludGhldGljIGtleSBtYXRlcmlhbA==\n-----END RSA PRIVATE KEY-----".into(),
            "<redacted>".into(),
        ));
        cases.push((
            "Bearer".into(),
            "Bearer synthetic-value123".into(),
            "Bearer <redacted>".into(),
        ));
        for key in [
            "API_KEY",
            "ACCESS_TOKEN",
            "CLIENT_SECRET",
            "PASSWORD",
            "DB_PASSWORD_FILE",
            "HTTP_AUTHORIZATION",
        ] {
            cases.push((
                key.into(),
                format!("{key}=synthetic-value123"),
                format!("{key}=<redacted>"),
            ));
        }
        cases.push((
            "quoted assignment".into(),
            "DB_PASSWORD=\"synthetic multi word value\"".into(),
            "DB_PASSWORD=\"<redacted>\"".into(),
        ));
        cases
    }

    // Port of test/suite/terminal-output-redaction.test.ts (senpi v2026.10.27-2).

    #[test]
    fn keeps_a_pem_opener_and_body_private_across_idle_pauses() {
        let (_, input, _) = secret_output_cases()
            .into_iter()
            .find(|(name, _, _)| name == "PEM")
            .unwrap();
        let mut runtime = SyntheticRuntime::new(true);
        for character in input.chars() {
            runtime.emit(&character.to_string());
            runtime.idle();
            assert!(["", "<redacted>"].contains(&runtime.full_output().as_str()));
        }
        runtime.finish();
        assert_eq!(runtime.full_output(), "<redacted>");
        assert!(runtime.timer_idle());
    }

    /// senpi#4358: fragments below a full public prefix remain ordinary output.
    #[test]
    fn flushes_idle_prompt_text_and_complete_controls() {
        for input in [
            "Enter name",
            "\x1b[10;5H",
            "Enter name\x1b[10;5H",
            "I",
            "e.g.",
            "git",
            "sk",
            "AI",
            "s",
            "g",
            "x",
            "A",
            "AK",
            "e",
            "C",
            "D",
            "eye",
        ] {
            let mut runtime = SyntheticRuntime::new(true);
            runtime.emit(input);
            runtime.idle();
            assert_eq!(runtime.observed(), input, "{input:?}");
            assert_eq!(runtime.state.read_delta().text, input, "{input:?}");
            runtime.emit(" next\n");
            assert_eq!(
                runtime.full_output(),
                format!("{input} next\n"),
                "{input:?}"
            );
        }
    }

    #[test]
    fn preserves_ordinary_words_continued_across_repeated_idle_pauses() {
        let mut runtime = SyntheticRuntime::new(true);
        for part in ["going to s", "l", "eep now"] {
            runtime.emit(part);
            runtime.idle();
        }
        assert_eq!(runtime.full_output(), "going to sleep now");
        runtime.finish();
        assert_eq!(runtime.full_output(), "going to sleep now");
    }

    #[test]
    fn re_evaluates_secrets_split_at_every_idle_boundary_and_suppresses_their_completion() {
        for (name, input, _) in secret_output_cases().into_iter().filter(|(name, _, _)| {
            name.starts_with("prefix") || ["AWS", "Google", "JWT"].contains(&name.as_str())
        }) {
            let minimum_length = if name.starts_with("prefix") {
                if input.starts_with("sk-") {
                    3
                } else {
                    input.find("synthetic").unwrap()
                }
            } else if name == "JWT" {
                3
            } else {
                4
            };
            for split in 1..input.len() {
                let mut runtime = SyntheticRuntime::new(true);
                runtime.emit(&input[..split]);
                runtime.idle();
                let released = if split < minimum_length {
                    &input[..split]
                } else {
                    ""
                };
                assert_eq!(runtime.full_output(), released, "{name} at {split}");
                runtime.idle();
                assert_eq!(runtime.full_output(), released, "{name} at {split}");
                runtime.emit(&format!("{} done\n", &input[split..]));
                assert_eq!(
                    runtime.full_output(),
                    format!("{released}<redacted> done\n"),
                    "{name} at {split}"
                );
                assert!(!runtime.full_output().contains(&input));
            }
        }
    }

    #[test]
    fn withholds_a_split_bearer_body_from_observers_retained_output_and_screen() {
        let mut runtime = SyntheticRuntime::new(true);
        let mut observed = String::new();
        for part in ["Bearer ", "abcdef", "1-ghijklmnop"] {
            runtime.emit(part);
            runtime.idle();
            observed.push_str(&runtime.observed());
            assert_eq!(runtime.full_output(), "Bearer ");
            assert_eq!(observed, "Bearer ");
            assert_eq!(runtime.screen_text(), "Bearer");
        }
        assert_eq!(runtime.state.read_delta().text, "Bearer ");
        runtime.finish();
        observed.push_str(&runtime.observed());
        assert_eq!(runtime.state.read_delta().text, "<redacted>");
        assert_eq!(runtime.full_output(), "Bearer <redacted>");
        assert_eq!(observed, "Bearer <redacted>");
        assert_eq!(runtime.screen_text(), "Bearer <redacted>");
    }

    #[test]
    fn protects_observers_delta_retained_output_and_screen() {
        for enabled in [false, true] {
            let mut runtime = SyntheticRuntime::new(enabled);
            let fixtures = secret_output_cases();
            let input = fixtures
                .iter()
                .map(|(_, input, _)| input.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            let expected = if enabled {
                fixtures
                    .iter()
                    .map(|(_, _, expected)| expected.as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                input.clone()
            };
            let mut observed = String::new();
            for character in input.chars() {
                runtime.emit(&character.to_string());
                observed.push_str(&runtime.observed());
                if enabled {
                    assert!(expected.starts_with(&observed), "{observed:?}");
                }
            }
            runtime.finish();
            observed.push_str(&runtime.observed());
            assert_eq!(runtime.full_output(), expected);
            assert_eq!(runtime.state.read_delta().text, expected);
            assert_eq!(runtime.state.read_delta().text, "");
            assert_eq!(observed, expected);
        }
    }

    #[tokio::test]
    async fn completion_handle_captures_output_and_exit_across_disposal() -> Result<(), RuntimeError>
    {
        let runtime = TerminalRuntimeSession::start(
            "echo",
            crate::shared::test_sh_options("stty -echo; printf 'handle_output'; exit 0"),
        )?;
        let handle = runtime.completion_handle();
        let mut exit = handle.exit_receiver();
        tokio::time::timeout(Duration::from_secs(5), async {
            while exit.borrow_and_update().is_none() {
                exit.changed().await.expect("exit sender");
            }
        })
        .await
        .map_err(|_| RuntimeError::WaitTimeout)?;

        runtime.dispose()?;

        let view = handle.exit_view();
        assert_eq!(view.exit_result.as_ref().and_then(|e| e.exit_code), Some(0));
        assert!(view.full_output().contains("handle_output"));
        Ok(())
    }

    #[test]
    fn on_dispose_fires_once_and_respects_removal() -> Result<(), RuntimeError> {
        let runtime =
            TerminalRuntimeSession::start("echo", crate::shared::test_sh_options("exit 0"))?;
        let fired = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let skipped = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fired_clone = Arc::clone(&fired);
        let skipped_clone = Arc::clone(&skipped);
        runtime.on_dispose(move || {
            fired_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        let removed_id = runtime.on_dispose(move || {
            skipped_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        runtime.remove_dispose_listener(removed_id);
        runtime.dispose()?;
        assert_eq!(fired.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(skipped.load(std::sync::atomic::Ordering::SeqCst), 0);
        Ok(())
    }
}
