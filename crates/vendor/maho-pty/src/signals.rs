#[cfg(unix)]
use crate::process_descendants::{signal_known, snapshot};
use crate::{PtyError, PtyResult};
#[cfg(unix)]
use maho_support::process_probe::KnownProcess;
#[cfg(windows)]
use portable_pty::win::WinChildKiller;
#[cfg(windows)]
use portable_pty::ChildKiller;
use portable_pty::{Child, MasterPty};
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
#[cfg(unix)]
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PtySignal {
    Hangup,
    Interrupt,
    Terminate,
    Kill,
}

impl PtySignal {
    pub(crate) fn parse(signal: &str) -> PtyResult<Self> {
        match signal.to_ascii_uppercase().as_str() {
            "HUP" | "SIGHUP" => Ok(Self::Hangup),
            "INT" | "SIGINT" => Ok(Self::Interrupt),
            "TERM" | "SIGTERM" => Ok(Self::Terminate),
            "KILL" | "SIGKILL" => Ok(Self::Kill),
            other => Err(PtyError::new(format!("unsupported signal: {other}"))),
        }
    }

    #[cfg(unix)]
    fn number(self) -> i32 {
        match self {
            Self::Hangup => libc::SIGHUP,
            Self::Interrupt => libc::SIGINT,
            Self::Terminate => libc::SIGTERM,
            Self::Kill => libc::SIGKILL,
        }
    }
}

/// The processes of one session and what they were told, shared by the session, its deadline and
/// its waiter. Signals work until [`close`](Self::close): a process of the command can outlive the
/// shell and still hold the terminal.
pub(crate) struct ProcessTree {
    #[cfg(unix)]
    root: Option<u32>,
    #[cfg(unix)]
    reaped: AtomicBool,
    process_group: Option<i32>,
    state: Mutex<TreeState>,
}

struct TreeState {
    closed: bool,
    #[cfg(unix)]
    stopping: Stopping,
    /// What earlier tree signals reached: still ours after its parent exited.
    #[cfg(unix)]
    known: Vec<KnownProcess>,
    #[cfg(windows)]
    processes: WindowsProcesses,
}

/// When the tree was last told to end.
#[cfg(unix)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Stopping {
    pub(crate) terminated_at: Option<Instant>,
    pub(crate) killed_at: Option<Instant>,
}

impl ProcessTree {
    pub(crate) fn new(master: &dyn MasterPty, child: &dyn Child) -> PtyResult<Self> {
        let root = child.process_id();
        Ok(Self {
            process_group: process_group(master).or_else(|| root.and_then(|pid| i32::try_from(pid).ok())),
            #[cfg(unix)]
            reaped: AtomicBool::new(false),
            state: Mutex::new(TreeState {
                closed: false,
                #[cfg(unix)]
                stopping: Stopping::default(),
                #[cfg(unix)]
                known: Vec::new(),
                #[cfg(windows)]
                processes: WindowsProcesses::new(child)?,
            }),
            #[cfg(unix)]
            root,
        })
    }

    pub(crate) fn process_group(&self) -> Option<i32> {
        self.process_group
    }

    fn state(&self) -> MutexGuard<'_, TreeState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the shell exited and was waited for.
    #[cfg(unix)]
    fn reaped(&self) -> bool {
        self.reaped.load(Ordering::SeqCst)
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.state().closed
    }

    /// From here on the pid of the shell may name a stranger.
    #[cfg(unix)]
    pub(crate) fn set_reaped(&self) {
        self.reaped.store(true, Ordering::SeqCst);
    }

    /// The session ended. No signal is under way when this returns and none is sent later.
    pub(crate) fn close(&self) {
        self.state().closed = true;
    }

    /// Terminate and Kill reach the whole tree, the others the process group. A process that is
    /// already gone is a success; one that refuses is an error.
    #[cfg(unix)]
    pub(crate) fn signal(&self, signal: PtySignal) -> PtyResult<()> {
        let mut state = self.state();
        if state.closed {
            return Err(PtyError::Closed);
        }
        let whole_tree = match signal {
            PtySignal::Terminate => {
                state.stopping.terminated_at = Some(Instant::now());
                true
            }
            PtySignal::Kill => {
                state.stopping.killed_at = Some(Instant::now());
                true
            }
            PtySignal::Hangup | PtySignal::Interrupt => false,
        };
        let running_root = self.root.filter(|_| !self.reaped());
        if whole_tree {
            // Before the signal: an exiting parent hands its children to init.
            for process in running_root.map(snapshot).unwrap_or_default() {
                if !state.known.contains(&process) {
                    state.known.push(process);
                }
            }
        }
        let number = signal.number();
        let outcome = if self.reaped() {
            match self.leftover_group().map(|group| send(-group, number)) {
                // macOS refuses a signal to a group whose members are all exiting.
                Some(Err(error))
                    if cfg!(target_os = "macos") && error.raw_os_error() == Some(libc::EPERM) =>
                {
                    Ok(())
                }
                outcome => outcome.unwrap_or(Ok(())),
            }
        } else {
            self.signal_running(running_root, number)
        };
        let descendants = if whole_tree {
            // A group signal succeeds when it reached any member, so each process is killed by itself
            // too: that is what tells about one that refused.
            let signalled_group = self.process_group.filter(|_| signal != PtySignal::Kill);
            signal_known(&state.known, signalled_group, number)
        } else {
            Ok(())
        };
        outcome?;
        // Only a refused kill leaves something running for good.
        if signal == PtySignal::Kill {
            descendants?;
        }
        Ok(())
    }

    #[cfg(unix)]
    fn signal_running(&self, root: Option<u32>, signal: i32) -> std::io::Result<()> {
        let direct = |outcome| match root.and_then(|pid| i32::try_from(pid).ok()) {
            Some(pid) => send(pid, signal),
            None => outcome,
        };
        let Some(group) = self.process_group else {
            return direct(Ok(()));
        };
        match kill(-group, signal) {
            // No such group, or (macOS) a group of exiting processes only: ask the shell itself.
            Err(error) if matches!(error.raw_os_error(), Some(libc::ESRCH | libc::EPERM)) => {
                direct(classify_signal_error(error))
            }
            outcome => outcome,
        }
    }

    /// The group of the exited shell while it still has members. They keep its id from being reused,
    /// so a process with that very pid means that the group emptied and the id has a new owner.
    #[cfg(unix)]
    fn leftover_group(&self) -> Option<i32> {
        let group = self.process_group?;
        (!exists(group) && exists(-group)).then_some(group)
    }

    #[cfg(unix)]
    pub(crate) fn stopping(&self) -> Stopping {
        self.state().stopping
    }

    /// Whether anything is left that this session may still signal after the shell exited.
    #[cfg(unix)]
    pub(crate) fn has_leftovers(&self) -> bool {
        self.leftover_group().is_some() || self.state().known.iter().any(KnownProcess::is_running)
    }

    /// Interrupt never comes here: the session types it into the console. Windows has no softer end
    /// for the other signals, so each one is a forced kill.
    #[cfg(windows)]
    pub(crate) fn signal(&self, _signal: PtySignal) -> PtyResult<()> {
        let mut state = self.state();
        if state.closed {
            return Err(PtyError::Closed);
        }
        state.processes.kill().map_err(PtyError::from)
    }

    /// See [`PtySession::kill_may_have_missed`](crate::PtySession::kill_may_have_missed).
    pub(crate) fn kill_may_have_missed(&self) -> bool {
        #[cfg(windows)]
        return self.state().processes.walked;
        #[cfg(not(windows))]
        false
    }

    /// Act as if Windows had refused the job.
    #[cfg(all(test, windows))]
    pub(crate) fn forget_job(&self) {
        self.state().processes.has_job = false;
    }

    /// Let what a finished command started on purpose live on after the session is forgotten.
    #[cfg(windows)]
    pub(crate) fn keep_leftovers(&self) -> PtyResult<()> {
        self.state()
            .processes
            .killer
            .keep_leftovers()
            .map_err(PtyError::from)
    }
}

#[cfg(unix)]
fn process_group(master: &dyn MasterPty) -> Option<i32> {
    // SAFETY: getpgrp takes nothing and always succeeds.
    let own = unsafe { libc::getpgrp() };
    // Group 1 must never be signalled: kill(-1) reaches every process of the user.
    master
        .process_group_leader()
        .filter(|group| *group > 1 && *group != own)
}

#[cfg(not(unix))]
fn process_group(_master: &dyn MasterPty) -> Option<i32> {
    None
}

#[cfg(unix)]
fn kill(target: i32, signal: i32) -> std::io::Result<()> {
    // SAFETY: kill takes plain integers; a negative target names a process group.
    if unsafe { libc::kill(target, signal) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Signal a pid, or a group when negative. One that is gone needs no signal.
#[cfg(unix)]
pub(crate) fn send(target: i32, signal: i32) -> std::io::Result<()> {
    kill(target, signal).or_else(classify_signal_error)
}

#[cfg(unix)]
fn classify_signal_error(error: std::io::Error) -> std::io::Result<()> {
    match error.raw_os_error() {
        Some(libc::ESRCH) => Ok(()),
        _ => Err(error),
    }
}

#[cfg(unix)]
fn exists(target: i32) -> bool {
    match kill(target, 0) {
        Ok(()) => true,
        Err(error) => error.raw_os_error() == Some(libc::EPERM),
    }
}

/// How a Windows session ends its processes: through the job the shell was created in, or, when the
/// system refused the job, through a walk over the process table.
#[cfg(windows)]
struct WindowsProcesses {
    /// Holds the handle of the shell, so its pid is not reused while the session lives.
    killer: Box<WinChildKiller>,
    /// The pid and creation time of the shell, for the walk.
    root: Option<(u32, u64)>,
    /// What refused the walk so far.
    refused: Vec<(u32, u64)>,
    has_job: bool,
    /// A walk ended the tree.
    walked: bool,
}

#[cfg(windows)]
impl WindowsProcesses {
    fn new(child: &dyn Child) -> PtyResult<Self> {
        let killer: Box<dyn ChildKiller> = child.clone_killer();
        let killer = killer
            .downcast::<WinChildKiller>()
            .map_err(|_| PtyError::new("the terminal started an unexpected kind of process"))?;
        let root = child
            .process_id()
            .and_then(|pid| Some((pid, crate::process_tree_windows::creation_time(pid)?)));
        Ok(Self {
            has_job: killer.has_job(),
            killer,
            root,
            refused: Vec::new(),
            walked: false,
        })
    }

    fn kill(&mut self) -> std::io::Result<()> {
        if self.has_job {
            return self.killer.kill();
        }
        self.walked = true;
        match self.root {
            Some((pid, created)) => {
                crate::process_tree_windows::terminate_process_tree(pid, created, &mut self.refused)
            }
            None => self.killer.kill(),
        }
    }
}

/// Windows refuses to terminate a process that already exited with ERROR_ACCESS_DENIED, the same
/// code as for a process it protects.
#[cfg(any(windows, test))]
pub(crate) fn classify_terminate_error(error: std::io::Error, exited: bool) -> std::io::Result<()> {
    const ERROR_ACCESS_DENIED: i32 = 5;
    if exited && error.raw_os_error() == Some(ERROR_ACCESS_DENIED) {
        Ok(())
    } else {
        Err(error)
    }
}

/// Whether `pid` names a live process. Access denied counts as alive: the process exists but
/// belongs to someone else.
#[cfg(windows)]
pub fn process_alive(pid: u32) -> bool {
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;
    const ERROR_ACCESS_DENIED: u32 = 5;
    unsafe extern "system" {
        fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> *mut std::ffi::c_void;
        fn GetExitCodeProcess(process: *mut std::ffi::c_void, exit_code: *mut u32) -> i32;
        fn CloseHandle(object: *mut std::ffi::c_void) -> i32;
        fn GetLastError() -> u32;
    }
    if pid == 0 {
        return false;
    }
    // SAFETY: OpenProcess takes plain integers; a null handle is checked before any use.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        // SAFETY: reads the calling thread's last-error value; no pointers involved.
        return unsafe { GetLastError() } == ERROR_ACCESS_DENIED;
    }
    let mut exit_code = 0u32;
    // SAFETY: `handle` is a live process handle and `exit_code` outlives the call.
    let queried = unsafe { GetExitCodeProcess(handle, &mut exit_code) };
    // SAFETY: `handle` came from OpenProcess and is closed exactly once.
    unsafe { CloseHandle(handle) };
    queried != 0 && exit_code == STILL_ACTIVE
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Error;

    #[test]
    fn a_refused_terminate_counts_only_when_the_process_had_exited() {
        for (code, exited, ended) in [
            (5, true, true),
            (5, false, false),
            // ERROR_NOT_SUPPORTED: its text also contains "os error 5".
            (50, false, false),
            (50, true, false),
            // ERROR_INVALID_HANDLE.
            (6, false, false),
        ] {
            let outcome = classify_terminate_error(Error::from_raw_os_error(code), exited);
            assert_eq!(outcome.is_ok(), ended, "{code} {exited}");
            if let Err(error) = outcome {
                assert_eq!(error.raw_os_error(), Some(code));
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_refused_signal_is_an_error_and_a_gone_process_is_not() {
        assert!(classify_signal_error(Error::from_raw_os_error(libc::ESRCH)).is_ok());
        for code in [libc::EPERM, libc::EINVAL] {
            let error = classify_signal_error(Error::from_raw_os_error(code)).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(code));
        }
    }

    #[test]
    fn signal_names_parse_with_and_without_the_prefix() {
        for (name, expected) in [
            ("SIGHUP", PtySignal::Hangup),
            ("int", PtySignal::Interrupt),
            ("SIGTERM", PtySignal::Terminate),
            ("kill", PtySignal::Kill),
        ] {
            assert_eq!(PtySignal::parse(name).unwrap(), expected);
        }
        assert!(PtySignal::parse("SIGWINCH").is_err());
    }
}
