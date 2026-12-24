//! Stopping a tool action that blocks its thread.
//!
//! A `browser` or `computer` action runs on a blocking thread while the call that wants it can be
//! cancelled at any moment (Esc, `/computer off`, the end of the session). The [`Interrupt`] of the
//! call is current on that thread: code that sends something asks [`check`] first, and code that
//! waits registers with [`on_abort`] what has to happen for the wait, and for whatever it waits
//! for, to end. Threads without a call are never interrupted.
use maho_ext_api::{AbortSignal, ToolError};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant};

/// Reason of a call its caller cancelled; the call ends as [`ToolError::Aborted`].
const CANCELLED: &str = "the call was cancelled";
/// How long a cancelled action may take to end before the user is told that it still runs.
const STOP_GRACE: Duration = Duration::from_secs(10);
const STILL_RUNNING: &str = "The running browser or computer action was told to stop but has not ended yet, so it may still finish.";

type Hook = Arc<dyn Fn() + Send + Sync>;
/// Tells the user something about a call whose result nobody may read any more.
pub type Warn = Arc<dyn Fn(&str) + Send + Sync>;

/// How a call acts on the user's own desktop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DesktopUse {
    /// Through the desktop engine, which has a stop of its own.
    Engine,
    /// Through the desktop daemon.
    Daemon,
}

#[derive(Default)]
struct State {
    aborted: Option<&'static str>,
    hooks: HashMap<u64, Hook>,
    next_hook: u64,
    desktop: Option<DesktopUse>,
    /// Why the action may go on although the call ended.
    doubt: Option<String>,
}

/// The cancellation of one tool call.
#[derive(Clone, Default)]
pub struct Interrupt(Arc<(Mutex<State>, Condvar)>);

thread_local! {
    static CURRENT: RefCell<Option<Interrupt>> = const { RefCell::new(None) };
}

fn current() -> Option<Interrupt> {
    CURRENT.with_borrow(Clone::clone)
}

/// Makes `interrupt` current while `job` runs.
fn with_current<R>(interrupt: Option<Interrupt>, job: impl FnOnce() -> R) -> R {
    struct Restore(Option<Interrupt>);
    impl Drop for Restore {
        fn drop(&mut self) {
            CURRENT.set(self.0.take());
        }
    }
    let _restore = Restore(CURRENT.replace(interrupt));
    job()
}

impl Interrupt {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs `job` as this call's action.
    pub fn enter<R>(&self, job: impl FnOnce() -> R) -> R {
        with_current(Some(self.clone()), job)
    }

    /// Ends the call's action; the first reason stands.
    pub fn abort(&self, reason: &'static str) {
        let hooks: Vec<Hook> = {
            let mut state = self.lock();
            if state.aborted.is_some() {
                return;
            }
            state.aborted = Some(reason);
            state.hooks.values().cloned().collect()
        };
        self.0.1.notify_all();
        // Not under the lock: a hook takes the lock of what it wakes.
        for hook in hooks {
            hook();
        }
    }

    fn aborted(&self) -> Option<&'static str> {
        self.lock().aborted
    }
}

/// Whether the current call was aborted.
pub fn is_aborted() -> bool {
    current().is_some_and(|call| call.aborted().is_some())
}

/// # Errors
/// The reason the current call was aborted for.
pub fn check() -> Result<(), String> {
    match current().and_then(|call| call.aborted()) {
        Some(reason) => Err(reason.to_owned()),
        None => Ok(()),
    }
}

/// Runs `job` to its end although the current call may be aborted: what puts things back, such as the
/// release of a pressed key.
pub fn cleanup<R>(job: impl FnOnce() -> R) -> R {
    with_current(None, job)
}

/// Unregisters its hook.
pub struct OnAbort(Option<(Interrupt, u64)>);

impl Drop for OnAbort {
    fn drop(&mut self) {
        if let Some((call, id)) = self.0.take() {
            call.lock().hooks.remove(&id);
        }
    }
}

/// Runs `hook` when the current call is aborted, at once when it already is.
#[must_use]
pub fn on_abort(hook: impl Fn() + Send + Sync + 'static) -> OnAbort {
    let Some(call) = current() else {
        return OnAbort(None);
    };
    let mut state = call.lock();
    if state.aborted.is_some() {
        drop(state);
        hook();
        return OnAbort(None);
    }
    let id = state.next_hook;
    state.next_hook += 1;
    state.hooks.insert(id, Arc::new(hook));
    drop(state);
    OnAbort(Some((call, id)))
}

/// Pauses the current action.
///
/// # Errors
/// The reason the call was aborted for, as soon as it is.
pub fn sleep(pause: Duration) -> Result<(), String> {
    let Some(call) = current() else {
        std::thread::sleep(pause);
        return Ok(());
    };
    let deadline = Instant::now() + pause;
    let mut state = call.lock();
    loop {
        if let Some(reason) = state.aborted {
            return Err(reason.to_owned());
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(());
        }
        state = call
            .0
            .1
            .wait_timeout(state, deadline - now)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
    }
}

/// Waits for `job`, which cannot be interrupted and does nothing that matters once nobody waits.
///
/// # Errors
/// The job's error, or the reason the call was aborted for.
pub fn abandonable<R: Send + 'static>(
    job: impl FnOnce() -> Result<R, String> + Send + 'static,
) -> Result<R, String> {
    let Some(call) = current() else {
        return job();
    };
    let (done, outcome) = mpsc::channel();
    let aborted = done.clone();
    std::thread::Builder::new()
        .name("browser-connect".into())
        .spawn(move || {
            let _ = done.send(Some(job()));
        })
        .map_err(|error| format!("cannot start a thread: {error}"))?;
    let _wake = on_abort(move || {
        let _ = aborted.send(None);
    });
    match outcome.recv() {
        Ok(Some(outcome)) => outcome,
        Ok(None) | Err(_) => Err(call
            .aborted()
            .unwrap_or("the connection attempt failed")
            .to_owned()),
    }
}

/// Records that the current call acts on the user's own desktop.
pub fn uses_desktop(kind: DesktopUse) {
    if let Some(call) = current() {
        call.lock().desktop = Some(kind);
    }
}

/// Records why the current call's action may go on although the call ends.
pub fn doubt(why: impl Into<String>) {
    if let Some(call) = current() {
        call.lock().doubt = Some(why.into());
    }
}

#[derive(Default)]
struct Live {
    calls: HashMap<u64, Interrupt>,
    next: u64,
}

/// The tool calls of one session that have not ended.
#[derive(Clone, Default)]
pub struct Calls(Arc<Mutex<Live>>);

/// Takes a call out of [`Calls`] when it is dropped.
struct Registration {
    calls: Calls,
    id: u64,
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.calls.lock().calls.remove(&self.id);
    }
}

/// A call in [`Calls`], until its last clone is dropped.
#[derive(Clone)]
pub struct Call {
    interrupt: Interrupt,
    _registration: Arc<Registration>,
}

impl Call {
    /// Runs `job` for this call on a blocking thread, and aborts it when `signal` is aborted or this
    /// future is dropped: the agent drops the future of a tool as soon as its signal is aborted. The
    /// outer error is that of a call that was aborted before its job succeeded; `warn` hears when an
    /// aborted action may go on.
    pub async fn run<R: Send + 'static>(
        &self,
        signal: &AbortSignal,
        warn: &Warn,
        job: impl FnOnce() -> Result<R, String> + Send + 'static,
    ) -> Result<Result<R, String>, ToolError> {
        signal.check()?;
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return Ok(self.interrupt.enter(job));
        };
        // Its other end sees when this future is gone.
        let (_waiting, abandoned) = tokio::sync::oneshot::channel::<()>();
        let signal = signal.clone();
        let cancelled = async move {
            tokio::select! {
                () = signal.cancelled() => {}
                _ = abandoned => {}
            }
        };
        // On a task of its own, so that it still stops the action when this future is dropped.
        runtime
            .spawn(self.clone().supervise(cancelled, Arc::clone(warn), job))
            .await
            .unwrap_or_else(|error| Ok(Err(format!("the action's task failed: {error}"))))
    }

    async fn supervise<R: Send + 'static>(
        self,
        cancelled: impl Future<Output = ()> + Send,
        warn: Warn,
        job: impl FnOnce() -> Result<R, String> + Send + 'static,
    ) -> Result<Result<R, String>, ToolError> {
        let call = self.interrupt.clone();
        let mut task = tokio::task::spawn_blocking(move || call.enter(job));
        let joined = tokio::select! {
            biased;
            joined = &mut task => joined,
            () = cancelled => {
                let call = self.interrupt.clone();
                // A hook writes to a pipe.
                let told = tokio::task::spawn_blocking(move || call.abort(CANCELLED)).await;
                if let Err(error) = told {
                    warn(&format!("Stopping the running action failed: {error}"));
                }
                if let Ok(joined) = tokio::time::timeout(STOP_GRACE, &mut task).await {
                    joined
                } else {
                    warn(STILL_RUNNING);
                    task.await
                }
            }
        };
        let outcome =
            joined.unwrap_or_else(|error| Err(format!("the action's task failed: {error}")));
        let (aborted, doubt) = {
            let state = self.interrupt.lock();
            (state.aborted, state.doubt.clone())
        };
        let (Some(reason), Err(_)) = (aborted, &outcome) else {
            return Ok(outcome);
        };
        if let Some(doubt) = doubt {
            warn(&doubt);
            return Err(ToolError::Message(doubt));
        }
        Err(if reason == CANCELLED {
            ToolError::Aborted
        } else {
            ToolError::Message(reason.to_owned())
        })
    }
}

impl Calls {
    fn lock(&self) -> MutexGuard<'_, Live> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn begin(&self) -> Call {
        let interrupt = Interrupt::default();
        let mut live = self.lock();
        let id = live.next;
        live.next += 1;
        live.calls.insert(id, interrupt.clone());
        drop(live);
        let calls = self.clone();
        Call {
            interrupt,
            _registration: Arc::new(Registration { calls, id }),
        }
    }

    /// Aborts the calls that act on the user's desktop in one of these ways.
    pub fn abort_desktop(&self, uses: &[DesktopUse], reason: &'static str) {
        self.abort_where(reason, |call| {
            call.lock().desktop.is_some_and(|kind| uses.contains(&kind))
        });
    }

    pub fn abort_all(&self, reason: &'static str) {
        self.abort_where(reason, |_| true);
    }

    fn abort_where(&self, reason: &'static str, wanted: impl Fn(&Interrupt) -> bool) {
        let live: Vec<Interrupt> = self.lock().calls.values().cloned().collect();
        for call in live.iter().filter(|call| wanted(call)) {
            call.abort(reason);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const LONG: Duration = Duration::from_secs(60);

    #[test]
    fn an_abort_wakes_what_waits_and_refuses_what_follows() {
        let call = Interrupt::default();
        let ran = Arc::new(AtomicUsize::new(0));
        let hooked = Arc::clone(&ran);
        let (waiting, waits) = mpsc::channel();
        let (sender, outcome) = mpsc::channel();
        let action = call.clone();
        std::thread::spawn(move || {
            action.enter(|| {
                let counter = Arc::clone(&hooked);
                let hook = on_abort(move || {
                    counter.fetch_add(1, Ordering::SeqCst);
                });
                let _ = waiting.send(());
                let slept = sleep(LONG);
                drop(hook);
                let late = Arc::clone(&hooked);
                let _late = on_abort(move || {
                    late.fetch_add(1, Ordering::SeqCst);
                });
                let _ = sender.send((slept, check(), cleanup(check)));
            });
        });
        waits.recv_timeout(LONG).expect("the action waits");

        call.abort("stopped");
        call.abort("again");

        let stopped = || Err("stopped".to_owned());
        let outcome = outcome.recv_timeout(LONG).expect("the action ends");
        assert_eq!(outcome, (stopped(), stopped(), Ok(())));
        assert_eq!(ran.load(Ordering::SeqCst), 2, "each hook ran once");
        assert_eq!(check(), Ok(()), "other threads are not interrupted");
    }

    #[test]
    fn only_the_wanted_calls_are_aborted() {
        let calls = Calls::default();
        let (page, engine, daemon) = (calls.begin(), calls.begin(), calls.begin());
        engine.interrupt.enter(|| uses_desktop(DesktopUse::Engine));
        daemon.interrupt.enter(|| uses_desktop(DesktopUse::Daemon));

        calls.abort_desktop(&[DesktopUse::Daemon], "stopped");
        assert_eq!(daemon.interrupt.aborted(), Some("stopped"));
        assert_eq!(engine.interrupt.aborted(), None);

        drop(engine);
        calls.abort_all("ended");
        assert_eq!(page.interrupt.aborted(), Some("ended"));
        assert_eq!(daemon.interrupt.aborted(), Some("stopped"));
        assert_eq!(calls.begin().interrupt.aborted(), None);
        assert_eq!(calls.lock().calls.len(), 2, "ended calls are forgotten");
    }
}
