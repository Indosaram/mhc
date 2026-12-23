#[cfg(unix)]
use crate::signals::{ProcessTree, PtySignal, Stopping};
use crate::{PtyError, PtyResult};
#[cfg(unix)]
use filedescriptor::{poll, pollfd, POLLIN};
use portable_pty::MasterPty;
#[cfg(unix)]
use std::fs::File;
use std::io::Read;
#[cfg(unix)]
use std::io::{PipeReader, PipeWriter, Write};
#[cfg(unix)]
use std::os::fd::{AsRawFd, BorrowedFd};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long the terminal must stay silent after the shell exited before a process that still holds
/// it is no longer waited for (upstream pipe-fallback.ts `EXIT_DRAIN_GRACE_MS`).
#[cfg(unix)]
pub(crate) const DRAIN_QUIET: Duration = Duration::from_millis(250);
/// The same for a holder that keeps printing, and for a killed one that is slow to exit.
#[cfg(unix)]
pub(crate) const DRAIN_LIMIT: Duration = Duration::from_secs(2);
/// How long processes that were asked to terminate may outlive the shell before they are killed
/// (upstream session.ts `DEFAULT_TERMINATE_GRACE_MS`).
#[cfg(unix)]
pub(crate) const TERMINATE_GRACE: Duration = Duration::from_secs(5);
/// What is still read once the drain gave up. More than a terminal buffers, so everything the shell
/// printed before it exited arrives, however slow the consumer is.
#[cfg(unix)]
const FINAL_READ_BYTES: usize = 256 * 1024;

/// The output side of a terminal, opened before the command starts so that a failure starts nothing.
#[cfg(unix)]
pub(crate) struct OutputSource {
    output: File,
    cancelled: PipeReader,
    cancel: PipeWriter,
}

#[cfg(unix)]
impl OutputSource {
    pub(crate) fn open(master: &dyn MasterPty) -> PtyResult<Self> {
        let fd = master
            .as_raw_fd()
            .ok_or_else(|| PtyError::new("the terminal has no descriptor"))?;
        // SAFETY: `master` owns the descriptor and is borrowed for the whole call.
        let output = unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned()?;
        let (cancelled, cancel) = std::io::pipe()?;
        Ok(Self {
            output: File::from(output),
            cancelled,
            cancel,
        })
    }
}

#[cfg(not(unix))]
pub(crate) struct OutputSource {
    output: Box<dyn Read + Send>,
}

#[cfg(not(unix))]
impl OutputSource {
    pub(crate) fn open(master: &dyn MasterPty) -> PtyResult<Self> {
        let output = master
            .try_clone_reader()
            .map_err(|error| PtyError::new(error.to_string()))?;
        Ok(Self { output })
    }
}

/// The thread that hands terminal output to the consumer. Dropping this leaves the thread reading
/// until the terminal closes.
pub(crate) struct OutputReader {
    thread: JoinHandle<()>,
    #[cfg(unix)]
    cancel: PipeWriter,
    #[cfg(unix)]
    progress: Arc<(Mutex<ReadProgress>, Condvar)>,
}

#[cfg(unix)]
#[derive(Default)]
struct ReadProgress {
    last_output: Option<Instant>,
    /// Every process that held the terminal closed it.
    ended: bool,
}

#[cfg(unix)]
pub(crate) fn spawn_reader(
    source: OutputSource,
    mut on_chunk: impl FnMut(&[u8]) + Send + 'static,
) -> OutputReader {
    let progress = Arc::new((Mutex::new(ReadProgress::default()), Condvar::new()));
    let thread_progress = Arc::clone(&progress);
    let OutputSource {
        output,
        cancelled,
        cancel,
    } = source;
    let thread = std::thread::spawn(move || {
        let (lock, changed) = &*thread_progress;
        let update = |apply: &dyn Fn(&mut ReadProgress)| {
            apply(&mut lock.lock().unwrap_or_else(PoisonError::into_inner));
        };
        let ended = read_output(output, cancelled, |chunk| {
            update(&|progress| progress.last_output = Some(Instant::now()));
            on_chunk(chunk);
        });
        on_chunk(&[]);
        update(&|progress| progress.ended = ended);
        changed.notify_all();
    });
    OutputReader {
        thread,
        cancel,
        progress,
    }
}

#[cfg(not(unix))]
pub(crate) fn spawn_reader(
    source: OutputSource,
    mut on_chunk: impl FnMut(&[u8]) + Send + 'static,
) -> OutputReader {
    let mut output = source.output;
    let thread = std::thread::spawn(move || {
        let mut buffer = [0_u8; 8192];
        while let Ok(count) = output.read(&mut buffer) {
            if count == 0 {
                break;
            }
            on_chunk(&buffer[..count]);
        }
        on_chunk(&[]);
    });
    OutputReader { thread }
}

/// Read until every holder closed the terminal (true) or until a byte on `cancelled` asks for the
/// end (false); in that case what is already buffered is still delivered.
#[cfg(unix)]
fn read_output(mut output: File, mut cancelled: PipeReader, mut on_read: impl FnMut(&[u8])) -> bool {
    let watch = |fd: i32| pollfd {
        fd,
        events: POLLIN,
        revents: 0,
    };
    let mut fds = [watch(output.as_raw_fd()), watch(cancelled.as_raw_fd())];
    let mut buffer = [0_u8; 8192];
    // Both descriptors at first, only the output once the cancel pipe has nothing more to say.
    let mut watched = fds.len();
    // How much may still be read, once cancelled.
    let mut left: Option<usize> = None;
    loop {
        match poll(&mut fds[..watched], left.map(|_| Duration::ZERO)) {
            Ok(_) => {}
            Err(filedescriptor::Error::Poll(error) | filedescriptor::Error::Io(error))
                if error.kind() == std::io::ErrorKind::Interrupted =>
            {
                continue;
            }
            // macOS cannot watch a descriptor above 1023. Losing the output would be worse than
            // losing the bound, so read it without watching.
            Err(_) => {
                fds[0].revents = POLLIN;
                watched = 1;
            }
        }
        if watched == 2 && fds[1].revents != 0 {
            // A closed pipe without a byte only means that nobody waits for this reader.
            if matches!(cancelled.read(&mut [0]), Ok(1)) {
                left = Some(FINAL_READ_BYTES);
            }
            watched = 1;
        }
        if fds[0].revents == 0 {
            if left.is_some() {
                return false;
            }
            continue;
        }
        let wanted = left.map_or(buffer.len(), |left| left.min(buffer.len()));
        if wanted == 0 {
            return false;
        }
        match output.read(&mut buffer[..wanted]) {
            // The end of the terminal reads as EIO on Linux and as 0 bytes on macOS.
            Ok(0) => return true,
            Ok(count) => {
                on_read(&buffer[..count]);
                left = left.map(|left| left - count);
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return true,
        }
    }
}

#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DrainStep {
    Wait(Duration),
    Kill,
    GiveUp,
}

/// What to do about a terminal that is still held at `now` although the shell exited at `exited`.
#[cfg(unix)]
pub(crate) fn drain_step(
    now: Instant,
    exited: Instant,
    last_output: Option<Instant>,
    stopping: Stopping,
    has_leftovers: impl FnOnce() -> bool,
) -> DrainStep {
    // After a kill, output no longer extends the wait: only the exit of the killed counts.
    let end = match stopping.killed_at {
        Some(killed) => killed.max(exited) + DRAIN_QUIET,
        None => {
            let quiet = last_output.map_or(exited, |last| last.max(exited)) + DRAIN_QUIET;
            quiet.min(exited + DRAIN_LIMIT)
        }
    };
    if now < end {
        return DrainStep::Wait(end - now);
    }
    let (told, grace) = match (stopping.killed_at, stopping.terminated_at) {
        (Some(killed), _) => (killed, DRAIN_LIMIT),
        (None, Some(terminated)) => (terminated, TERMINATE_GRACE),
        (None, None) => return DrainStep::GiveUp,
    };
    if !has_leftovers() {
        DrainStep::GiveUp
    } else if now < told.max(exited) + grace {
        DrainStep::Wait(DRAIN_QUIET)
    } else if stopping.killed_at.is_none() {
        DrainStep::Kill
    } else {
        DrainStep::GiveUp
    }
}

#[cfg(unix)]
impl OutputReader {
    /// Deliver the last output of a shell that just exited. Returns whether the terminal was closed;
    /// if not, a process that left the session still holds it. Signals to `tree` work meanwhile.
    pub(crate) fn finish(mut self, tree: &ProcessTree) -> bool {
        let exited = Instant::now();
        let (lock, changed) = &*self.progress;
        loop {
            let last_output = {
                let progress = lock.lock().unwrap_or_else(PoisonError::into_inner);
                if progress.ended {
                    break;
                }
                progress.last_output
            };
            let step = drain_step(Instant::now(), exited, last_output, tree.stopping(), || {
                tree.has_leftovers()
            });
            match step {
                DrainStep::Wait(duration) => {
                    let progress = lock.lock().unwrap_or_else(PoisonError::into_inner);
                    drop(changed.wait_timeout_while(progress, duration, |progress| !progress.ended));
                }
                DrainStep::Kill => {
                    // A refusal leaves the terminal held, and that is what this function reports.
                    let _ = tree.signal(PtySignal::Kill);
                }
                DrainStep::GiveUp => {
                    // Fails only when the reader is already gone.
                    let _ = self.cancel.write_all(&[0]);
                    break;
                }
            }
        }
        let _ = self.thread.join();
        let progress = lock.lock().unwrap_or_else(PoisonError::into_inner);
        progress.ended
    }
}

#[cfg(not(unix))]
impl OutputReader {
    /// Deliver the last output. The terminal must be closed before.
    pub(crate) fn finish(self) {
        let _ = self.thread.join();
    }
}

/// The deadline thread of a session started with a timeout.
///
/// The thread waits on a condition variable instead of sleeping through the whole deadline, so a
/// command that exits early releases it at once instead of leaving a sleeper behind for the rest of
/// the timeout. Dropping the guard cancels the wait and joins the thread; [`TimeoutGuard::detach`]
/// leaves the wait armed, which is what a session dropped before its child was reaped needs: there
/// the deadline thread is the only thing left that can still kill the abandoned child.
pub(crate) struct TimeoutGuard {
    state: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl TimeoutGuard {
    /// Leave the deadline armed after the guard itself is dropped.
    pub(crate) fn detach(mut self) {
        self.handle = None;
    }
}

impl Drop for TimeoutGuard {
    fn drop(&mut self) {
        let Some(handle) = self.handle.take() else {
            return;
        };
        *self.state.0.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.state.1.notify_all();
        let _ = handle.join();
    }
}

pub(crate) fn spawn_timeout(timeout: Duration, on_deadline: impl FnOnce() + Send + 'static) -> TimeoutGuard {
    // `true` means the owner released the deadline; the thread holds its own reference, so a
    // detached guard cannot set it and the deadline still runs its course.
    let state = Arc::new((Mutex::new(false), Condvar::new()));
    let thread_state = Arc::clone(&state);
    let handle = std::thread::spawn(move || {
        let (lock, wake) = &*thread_state;
        let started = Instant::now();
        let released = {
            let mut released = lock.lock().unwrap_or_else(PoisonError::into_inner);
            loop {
                if *released {
                    break true;
                }
                // `wait_timeout` can wake without the timeout elapsing; the deadline is measured
                // from the start, so an early wake only re-arms the remaining time.
                match timeout.checked_sub(started.elapsed()) {
                    Some(left) if !left.is_zero() => {
                        let (guard, _) = wake
                            .wait_timeout(released, left)
                            .unwrap_or_else(PoisonError::into_inner);
                        released = guard;
                    }
                    _ => break false,
                }
            }
        };
        if !released {
            on_deadline();
        }
    });
    TimeoutGuard {
        state,
        handle: Some(handle),
    }
}
