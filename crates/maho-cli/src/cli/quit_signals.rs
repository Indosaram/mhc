//! The outside requests to end a run: signals on Unix, console events on Windows.

use std::{
    task::{Context, Poll},
    time::Duration,
};
use tokio::time::Instant;

/// Windows ends a process about 5 s after it told it that the console closes. The cleanup stops
/// before that, so that mhc still exits by itself.
const CONSOLE_CLOSE_LIMIT: Duration = Duration::from_secs(4);
/// The most one step before the session cleanup may take of that time.
const CONSOLE_CLOSE_STEP_LIMIT: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuitSignal {
    /// SIGINT; Ctrl+C and Ctrl+Break on Windows.
    Interrupt,
    /// SIGTERM; on Windows the console window closes, the user logs off or the system shuts down.
    Terminate,
    #[cfg(unix)]
    Hangup,
}

impl QuitSignal {
    /// The exit code of a print run that it ended.
    pub fn exit_code(self) -> i32 {
        match self {
            Self::Interrupt => 130,
            Self::Terminate => 143,
            #[cfg(unix)]
            Self::Hangup => 129,
        }
    }
}

/// Listens for the quit signals as long as it lives.
///
/// senpi `registerSignalHandlers`: SIGTERM/SIGHUP shut down gracefully. SIGINT is one of them because
/// tokio never puts its default action back once a listener existed, so without this an outside
/// `kill -INT` would do nothing.
#[cfg(unix)]
pub struct QuitSignals {
    terminate: tokio::signal::unix::Signal,
    hangup: tokio::signal::unix::Signal,
    interrupt: tokio::signal::unix::Signal,
}

/// Listens for the console events that end a run as long as it lives. After close, logoff and
/// shutdown tokio keeps Windows waiting for the process, which has to exit by itself.
#[cfg(windows)]
pub struct QuitSignals {
    ctrl_c: tokio::signal::windows::CtrlC,
    ctrl_break: tokio::signal::windows::CtrlBreak,
    close: tokio::signal::windows::CtrlClose,
    logoff: tokio::signal::windows::CtrlLogoff,
    shutdown: tokio::signal::windows::CtrlShutdown,
}

/// How long the main thread may take to notice SIGTERM. A process that takes the session over kills
/// this one after 3 s (`EXIT_GRACE` in maho-core), so the cleanup below has to come before that.
#[cfg(unix)]
const UNANSWERED_LIMIT: Duration = Duration::from_secs(2);
/// Whether the main thread took a SIGTERM and now quits in order.
#[cfg(unix)]
static ANSWERED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Ends mhc when SIGTERM arrives while the main thread hangs, for example in a system call on a
/// drive that does not answer: that thread also runs the event loop that handles the signal.
#[cfg(unix)]
fn end_when_unanswered() -> Result<(), String> {
    use std::sync::atomic::Ordering;
    static STARTED: std::sync::Once = std::sync::Once::new();
    let mut started = Ok(());
    STARTED.call_once(|| {
        started = std::thread::Builder::new()
            .name("quit-watch".to_owned())
            .spawn(|| {
                let terminated = tokio::runtime::Builder::new_current_thread()
                    .enable_io()
                    .build()
                    .and_then(|runtime| {
                        runtime.block_on(async {
                            use tokio::signal::unix::{SignalKind, signal};
                            signal(SignalKind::terminate())?.recv().await;
                            Ok(())
                        })
                    });
                if let Err(error) = terminated {
                    maho_core::hidden_stdout_log::append_debug_note(&format!(
                        "cannot watch for an unanswered SIGTERM: {error}"
                    ));
                    return;
                }
                std::thread::sleep(UNANSWERED_LIMIT);
                if ANSWERED.load(Ordering::SeqCst) {
                    return;
                }
                crate::utils::shell::kill_tracked_detached_children();
                maho_core::hidden_stdout_log::append_debug_note(
                    "the main thread did not answer SIGTERM; ended without the session cleanup",
                );
                maho_tui::terminal::reset_abandoned_terminal();
                std::process::exit(QuitSignal::Terminate.exit_code());
            })
            .map(drop)
            .map_err(|error| error.to_string());
    });
    started
}

impl QuitSignals {
    #[cfg(unix)]
    pub fn listen() -> Result<Self, String> {
        use tokio::signal::unix::{SignalKind, signal};
        end_when_unanswered()?;
        let listen = |kind: SignalKind| signal(kind).map_err(|error| error.to_string());
        Ok(Self {
            terminate: listen(SignalKind::terminate())?,
            hangup: listen(SignalKind::hangup())?,
            interrupt: listen(SignalKind::interrupt())?,
        })
    }

    #[cfg(windows)]
    pub fn listen() -> Result<Self, String> {
        use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close, ctrl_logoff, ctrl_shutdown};
        let failed = |error: std::io::Error| error.to_string();
        Ok(Self {
            ctrl_c: ctrl_c().map_err(failed)?,
            ctrl_break: ctrl_break().map_err(failed)?,
            close: ctrl_close().map_err(failed)?,
            logoff: ctrl_logoff().map_err(failed)?,
            shutdown: ctrl_shutdown().map_err(failed)?,
        })
    }

    /// Waits for the next quit signal.
    pub async fn recv(&mut self) -> QuitSignal {
        std::future::poll_fn(|context| self.poll_recv(context)).await
    }

    #[cfg(unix)]
    fn poll_recv(&mut self, context: &mut Context<'_>) -> Poll<QuitSignal> {
        if self.terminate.poll_recv(context).is_ready() {
            ANSWERED.store(true, std::sync::atomic::Ordering::SeqCst);
            Poll::Ready(QuitSignal::Terminate)
        } else if self.hangup.poll_recv(context).is_ready() {
            Poll::Ready(QuitSignal::Hangup)
        } else {
            self.poll_interrupt(context).map(|()| QuitSignal::Interrupt)
        }
    }

    #[cfg(windows)]
    fn poll_recv(&mut self, context: &mut Context<'_>) -> Poll<QuitSignal> {
        if self.close.poll_recv(context).is_ready()
            || self.logoff.poll_recv(context).is_ready()
            || self.shutdown.poll_recv(context).is_ready()
        {
            Poll::Ready(QuitSignal::Terminate)
        } else {
            self.poll_interrupt(context).map(|()| QuitSignal::Interrupt)
        }
    }

    #[cfg(unix)]
    fn poll_interrupt(&mut self, context: &mut Context<'_>) -> Poll<()> {
        self.interrupt.poll_recv(context).map(|_| ())
    }

    #[cfg(windows)]
    fn poll_interrupt(&mut self, context: &mut Context<'_>) -> Poll<()> {
        if self.ctrl_c.poll_recv(context).is_ready()
            || self.ctrl_break.poll_recv(context).is_ready()
        {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }

    /// Forgets the Ctrl+C presses of a hand-off, which were meant for the program that had the
    /// terminal. Call it once the terminal is in raw mode again, where the key sends no signal.
    pub async fn discard_interrupts(&mut self) {
        // Yielding runs the Unix signal driver, so a press caught just now has reached the listener.
        tokio::task::yield_now().await;
        let mut context = Context::from_waker(std::task::Waker::noop());
        while self.poll_interrupt(&mut context).is_ready() {}
    }
}

/// A quit that a signal asked for, with the time its cleanup has.
#[derive(Clone, Copy)]
pub struct Quit {
    /// When mhc has to be gone; `None` when nobody ends it from outside.
    deadline: Option<Instant>,
}

impl Quit {
    pub fn new(signal: QuitSignal) -> Self {
        Self::on(signal, cfg!(windows))
    }

    fn on(signal: QuitSignal, windows: bool) -> Self {
        Self {
            deadline: (windows && signal == QuitSignal::Terminate)
                .then(|| Instant::now() + CONSOLE_CLOSE_LIMIT),
        }
    }

    /// Whether the system ends mhc if it does not exit in time.
    pub fn has_deadline(&self) -> bool {
        self.deadline.is_some()
    }

    /// `wanted`, or the time that is left if that is less.
    pub fn at_most(&self, wanted: Duration) -> Duration {
        self.deadline.map_or(wanted, |deadline| {
            deadline
                .saturating_duration_since(Instant::now())
                .min(wanted)
        })
    }

    /// Runs one step before the session cleanup. With a deadline a slow step is given up, so that
    /// the session is still saved.
    pub async fn step(&self, name: &str, work: impl Future<Output = ()>) {
        if !self.finishes(work).await {
            maho_core::hidden_stdout_log::append_debug_note(&format!(
                "{name} took too long while the console closed; went on without it"
            ));
        }
    }

    /// Whether `work` ended within the time of one step.
    async fn finishes(&self, work: impl Future<Output = ()>) -> bool {
        if self.deadline.is_none() {
            work.await;
            return true;
        }
        let limit = self.at_most(CONSOLE_CLOSE_STEP_LIMIT);
        tokio::time::timeout(limit, work).await.is_ok()
    }

    /// Ends the commands that would outlive mhc. They go first: saving can wait, and what still runs
    /// when Windows ends mhc is left behind. On a thread, because the kill blocks.
    pub async fn end_tracked_children(&self) {
        self.step("ending the running commands", async {
            let kill =
                tokio::task::spawn_blocking(crate::utils::shell::kill_tracked_detached_children);
            if let Err(error) = kill.await {
                maho_core::hidden_stdout_log::append_debug_note(&format!(
                    "ending the running commands failed: {error}"
                ));
            }
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_quit_signal_has_its_exit_code() {
        assert_eq!(QuitSignal::Interrupt.exit_code(), 130);
        assert_eq!(QuitSignal::Terminate.exit_code(), 143);
        #[cfg(unix)]
        assert_eq!(QuitSignal::Hangup.exit_code(), 129);
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_closing_windows_console_limits_the_cleanup() {
        let long = Duration::from_secs(3600);
        for (signal, windows) in [
            (QuitSignal::Interrupt, true),
            (QuitSignal::Interrupt, false),
            (QuitSignal::Terminate, false),
        ] {
            let quit = Quit::on(signal, windows);
            assert!(!quit.has_deadline(), "{signal:?} {windows}");
            assert_eq!(quit.at_most(long), long);
        }

        let closing = Quit::on(QuitSignal::Terminate, true);
        assert!(closing.has_deadline());
        assert_eq!(closing.at_most(long), CONSOLE_CLOSE_LIMIT);
        assert_eq!(closing.at_most(Duration::ZERO), Duration::ZERO);
        tokio::time::advance(long).await;
        assert_eq!(closing.at_most(long), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stuck_step_leaves_time_to_save_the_session_when_the_console_closes() {
        let closing = Quit::on(QuitSignal::Terminate, true);
        // Two steps come before the session cleanup, and neither ends.
        assert!(!closing.finishes(std::future::pending()).await);
        assert!(!closing.finishes(std::future::pending()).await);
        let left = closing.at_most(Duration::MAX);
        assert!(left >= Duration::from_millis(1900), "{left:?}");
    }
}
