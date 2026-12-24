//! Port of senpi `packages/pty/src/pipe-fallback.ts`: a plain child-process pipe backend used
//! when `SENPI_PTY_FORCE_PIPE` is set (memory reflection/facts children set it), or when the system
//! has no pseudo terminal to give.
use maho_pty::{PtyError, PtyExit, PtyResult, PtySessionOptions};
#[cfg(windows)]
use maho_tool_child::windows_job::{WindowsJob, load_kernel32_job, resume_process};
use std::io::{Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

pub const PIPE_FALLBACK_NOTE: &str = "Running with child_process pipe fallback because no PTY backend is active; terminal screen state and resize are unavailable.";

pub fn is_pipe_fallback_forced(value: Option<&str>) -> bool {
    matches!(value, Some("1" | "true"))
}

pub fn should_use_pipe_fallback(value: Option<&str>) -> bool {
    is_pipe_fallback_forced(value)
}

/// `terminateChildTree`: signal the child's whole process group on POSIX (the child leads its own
/// group, and grandchildren inheriting the pipes would otherwise keep them open), falling back to
/// a direct kill when the group is already gone.
#[cfg(unix)]
pub fn terminate_child_tree(pid: u32, signal: &str) -> PtyResult<&'static str> {
    use nix::sys::signal::{Signal, kill, killpg};
    use std::str::FromStr;
    let name = signal.to_ascii_uppercase();
    let name = if name.starts_with("SIG") {
        name
    } else {
        format!("SIG{name}")
    };
    let signal =
        Signal::from_str(&name).map_err(|error| PtyError::from(std::io::Error::from(error)))?;
    let pid = nix::unistd::Pid::from_raw(
        i32::try_from(pid).map_err(|error| PtyError::from(std::io::Error::other(error)))?,
    );
    signalled(killpg(pid, signal), || kill(pid, signal))
        .map_err(|error| PtyError::from(std::io::Error::from(error)))
}

/// What the signal to the group, or else to the child itself, reached.
#[cfg(unix)]
fn signalled(
    group: nix::Result<()>,
    direct: impl FnOnce() -> nix::Result<()>,
) -> nix::Result<&'static str> {
    use nix::errno::Errno;
    let Err(refused) = group else {
        return Ok("group");
    };
    match direct() {
        Ok(()) => Ok("direct"),
        // The child is gone, but what it started refuses. macOS also refuses a signal to a group
        // whose members are all exiting.
        Err(Errno::ESRCH) if refused == Errno::EPERM && !cfg!(target_os = "macos") => Err(refused),
        Err(Errno::ESRCH) => Ok("direct"),
        Err(error) => Err(error),
    }
}

/// The child of a session as a kill finds it: with everything it started.
#[derive(Clone)]
struct ChildTree {
    pid: u32,
    /// Tells the child from a later process with its pid.
    #[cfg(windows)]
    created: Option<u64>,
    /// Holds everything the child starts. `None` when Windows refused it.
    #[cfg(windows)]
    job: Option<Arc<ChildJob>>,
    #[cfg(windows)]
    walk: Arc<Mutex<Walk>>,
}

/// Ends the child with everything below it when it is told to, and nothing when it is closed: what a
/// command started on purpose outlives a normal end.
#[cfg(windows)]
struct ChildJob(WindowsJob);

#[cfg(windows)]
impl Drop for ChildJob {
    fn drop(&mut self) {
        self.0.close();
    }
}

#[cfg(windows)]
impl ChildJob {
    fn holding(pid: u32) -> Option<Arc<Self>> {
        WindowsJob::holding_until_terminated(load_kernel32_job()?, pid)
            .inspect_err(|error| {
                maho_ext_api::diagnostic(&format!(
                    "pipe fallback: process {pid} runs without a job object: {error}"
                ));
            })
            .ok()
            .map(|job| Arc::new(Self(job)))
    }
}

/// The kills of a child so far, each a walk from parent to child beside the end of its job.
#[cfg(windows)]
#[derive(Default)]
struct Walk {
    /// What refused so far, for the next kill.
    refused: Vec<(u32, u64)>,
    /// A kill had no job to end.
    alone: bool,
}

impl ChildTree {
    fn of(child: &Child) -> Self {
        Self {
            pid: child.id(),
            #[cfg(windows)]
            created: maho_pty::creation_time(child.id()),
            #[cfg(windows)]
            job: ChildJob::holding(child.id()),
            #[cfg(windows)]
            walk: Arc::default(),
        }
    }

    /// See [`PipeFallbackSession::kill_may_have_missed`].
    fn kill_may_have_missed(&self) -> bool {
        #[cfg(windows)]
        return self
            .walk
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .alone;
        #[cfg(not(windows))]
        false
    }

    /// A process that is already gone is a success; one that refuses is an error.
    #[cfg(unix)]
    fn terminate(&self, signal: &str) -> PtyResult<()> {
        terminate_child_tree(self.pid, signal).map(|_| ())
    }

    /// Windows has no softer end, so every signal is a forced kill. A process that is already gone is
    /// a success; one that refuses is an error, unless the job ends it.
    ///
    /// The walk finds what is outside the job, the job what lost its parent. The walk comes first: it
    /// needs the parents.
    #[cfg(windows)]
    fn terminate(&self, _signal: &str) -> PtyResult<()> {
        let mut walk = self
            .walk
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let walked = self.walk_tree(&mut walk.refused);
        let Some(job) = &self.job else {
            walk.alone = true;
            return walked;
        };
        let members = job.0.member_pids();
        job.0.terminate(1)?;
        if walk.refused.is_empty() {
            return walked;
        }
        walk.refused
            .retain(|(pid, _)| !members.contains(&u64::from(*pid)));
        if walk.refused.is_empty() {
            Ok(())
        } else {
            walked
        }
    }

    #[cfg(windows)]
    fn walk_tree(&self, refused: &mut Vec<(u32, u64)>) -> PtyResult<()> {
        let created = self.created.ok_or_else(|| {
            PtyError::from(std::io::Error::other(format!(
                "process {} was not killed: the system does not tell when it started",
                self.pid
            )))
        })?;
        maho_pty::terminate_process_tree(self.pid, created, refused).map_err(PtyError::from)
    }
}

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(windows)]
const CREATE_SUSPENDED: u32 = 0x0000_0004;

pub struct PipeFallbackSession {
    tree: ChildTree,
    child: Option<Child>,
    stdin: Mutex<Option<ChildStdin>>,
    readers: Vec<JoinHandle<()>>,
    finished: Arc<AtomicBool>,
    kill_requested: Arc<AtomicBool>,
    timed_out: Arc<AtomicBool>,
    timeout_cancel: Option<Sender<()>>,
}

impl PipeFallbackSession {
    pub fn start(
        options: &PtySessionOptions,
        on_chunk: impl FnMut(&[u8]) + Send + 'static,
    ) -> PtyResult<Self> {
        if options.timeout.is_some_and(|timeout| timeout.is_zero()) {
            return Err(PtyError::from(std::io::Error::other(
                "Invalid timeoutMs: must be a finite positive number",
            )));
        }
        options.check_cwd()?;
        let mut command = Command::new(&options.command);
        if options.exact_env {
            command.env_clear();
        }
        command
            .args(&options.args)
            .envs(options.non_utf8_env.iter().cloned())
            .envs(options.env.iter().cloned())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for key in &options.env_remove {
            command.env_remove(key);
        }
        if let Some(cwd) = &options.cwd {
            command.current_dir(cwd);
        }
        // Match detached:true on POSIX: a new session has no controlling terminal,
        // so programs opening /dev/tty cannot steal keystrokes from the TUI.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            #[allow(unsafe_code)]
            // SAFETY: setsid() is async-signal-safe and runs only in the child
            // between fork and exec. The hook does not allocate or acquire locks.
            unsafe {
                command.pre_exec(|| {
                    if libc::setsid() == -1 {
                        Err(std::io::Error::last_os_error())
                    } else {
                        Ok(())
                    }
                });
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // Suspended until it is in its job, so nothing it starts is outside.
            command.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
        }
        let mut child = command.spawn().map_err(|error| {
            PtyError::from(std::io::Error::new(
                error.kind(),
                format!(
                    "Failed to spawn pipe fallback command \"{}\": {error}",
                    options.command
                ),
            ))
        })?;
        let tree = ChildTree::of(&child);
        #[cfg(windows)]
        if let Err(error) = resume_process(child.id()) {
            child.kill()?;
            child.wait()?;
            return Err(error.into());
        }
        let sink = Arc::new(Mutex::new(on_chunk));
        let mut readers = Vec::new();
        let streams: [Option<Box<dyn Read + Send>>; 2] = [
            child
                .stdout
                .take()
                .map(|stream| Box::new(stream) as Box<dyn Read + Send>),
            child
                .stderr
                .take()
                .map(|stream| Box::new(stream) as Box<dyn Read + Send>),
        ];
        for mut stream in streams.into_iter().flatten() {
            let sink = Arc::clone(&sink);
            readers.push(std::thread::spawn(move || {
                let mut buffer = [0_u8; 8192];
                while let Ok(count) = stream.read(&mut buffer) {
                    if count == 0 {
                        break;
                    }
                    if let Ok(mut sink) = sink.lock() {
                        (*sink)(&buffer[..count]);
                    }
                }
            }));
        }
        let finished = Arc::new(AtomicBool::new(false));
        let timed_out = Arc::new(AtomicBool::new(false));
        let timeout_cancel = options.timeout.map(|timeout| {
            let tree = tree.clone();
            let (sender, receiver) = std::sync::mpsc::channel::<()>();
            let finished = Arc::clone(&finished);
            let timed_out = Arc::clone(&timed_out);
            std::thread::spawn(move || {
                if receiver.recv_timeout(timeout) == Err(RecvTimeoutError::Timeout)
                    && !finished.load(Ordering::SeqCst)
                {
                    timed_out.store(true, Ordering::SeqCst);
                    if let Err(error) = tree.terminate("SIGTERM") {
                        maho_ext_api::diagnostic(&format!(
                            "pipe fallback timeout kill failed: {error}"
                        ));
                    }
                }
            });
            sender
        });
        Ok(Self {
            tree,
            stdin: Mutex::new(child.stdin.take()),
            child: Some(child),
            readers,
            finished,
            kill_requested: Arc::new(AtomicBool::new(false)),
            timed_out,
            timeout_cancel,
        })
    }

    pub fn pid(&self) -> u32 {
        self.tree.pid
    }
    pub fn write(&self, bytes: &[u8]) -> PtyResult<()> {
        if self.finished.load(Ordering::SeqCst) {
            return Err(PtyError::from(std::io::Error::other(
                "Cannot write to pipe fallback stdin: session has exited.",
            )));
        }
        let mut stdin = self.stdin.lock().map_err(|_| {
            PtyError::from(std::io::Error::other("pipe fallback stdin lock poisoned"))
        })?;
        let stdin = stdin.as_mut().ok_or_else(|| {
            PtyError::from(std::io::Error::other(
                "Cannot write to pipe fallback stdin: child stdin is unavailable.",
            ))
        })?;
        stdin.write_all(bytes)?;
        stdin.flush()?;
        Ok(())
    }

    pub fn resize(&self, cols: u16, rows: u16) -> PtyResult<()> {
        Err(PtyError::from(std::io::Error::other(format!(
            "Cannot resize pipe fallback session to {cols}x{rows}: child_process pipes are not a PTY; session is still valid."
        ))))
    }

    /// End the command with everything it started. An error means that something was not killed.
    pub fn kill(&self, signal: &str) -> PtyResult<()> {
        self.kill_with(|| self.tree.terminate(signal))
    }

    /// Whether the command was killed without a job object, which Windows had refused. What it left
    /// in the background is not found then and may still run.
    pub fn kill_may_have_missed(&self) -> bool {
        self.tree.kill_may_have_missed()
    }

    fn kill_with(&self, terminate: impl FnOnce() -> PtyResult<()>) -> PtyResult<()> {
        if self.finished.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.kill_requested.store(true, Ordering::SeqCst);
        let result = terminate();
        if result.is_err() {
            // Still running, so its own end is not a cancelled one.
            self.kill_requested.store(false, Ordering::SeqCst);
        }
        result
    }

    /// Settles like upstream's `close` event: after the child exits AND its stdio pipes are drained.
    pub fn wait_in_background(&mut self) -> PtyResult<JoinHandle<PtyResult<PtyExit>>> {
        let mut child = self.child.take().ok_or_else(|| {
            PtyError::from(std::io::Error::other(
                "pipe fallback session is already being waited on",
            ))
        })?;
        let readers = std::mem::take(&mut self.readers);
        let finished = Arc::clone(&self.finished);
        let kill_requested = Arc::clone(&self.kill_requested);
        let timed_out = Arc::clone(&self.timed_out);
        let timeout_cancel = self.timeout_cancel.take();
        Ok(std::thread::spawn(move || {
            let status = child.wait()?;
            for reader in readers {
                let _ = reader.join();
            }
            finished.store(true, Ordering::SeqCst);
            drop(timeout_cancel);
            let timed_out = timed_out.load(Ordering::SeqCst);
            Ok(PtyExit {
                exit_code: status.code(),
                cancelled: kill_requested.load(Ordering::SeqCst) || timed_out,
                timed_out,
            })
        }))
    }
}

#[cfg(test)]
mod kill_tests {
    use super::*;
    use std::sync::mpsc::Receiver;
    use std::time::Duration;

    /// The exit of `session`, received with a bound so that a surviving process fails the test.
    fn exit_of(session: &mut PipeFallbackSession) -> PtyResult<Receiver<PtyResult<PtyExit>>> {
        let waiter = session.wait_in_background()?;
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            if let Ok(exit) = waiter.join() {
                let _ = sender.send(exit);
            }
        });
        Ok(receiver)
    }

    const LIMIT: Duration = Duration::from_secs(20);

    #[test]
    fn a_refused_kill_is_an_error_and_the_command_goes_on() -> PtyResult<()> {
        let mut session =
            PipeFallbackSession::start(&crate::shared::test_sh_options("read value"), |_| {})?;
        let exit = exit_of(&mut session)?;
        let refused = || {
            Err(PtyError::from(std::io::Error::from(
                std::io::ErrorKind::PermissionDenied,
            )))
        };
        assert_eq!(session.kill_with(refused), refused());

        session.write(b"answer\n")?;
        let exit = exit.recv_timeout(LIMIT).expect("the command ends")?;
        assert_eq!((exit.exit_code, exit.cancelled), (Some(0), false));
        // Nothing is left to refuse a kill now.
        assert_eq!(session.kill_with(refused), Ok(()));
        Ok(())
    }

    #[cfg(windows)]
    fn cmd(command: &str) -> PtySessionOptions {
        PtySessionOptions::new("cmd.exe")
            .arg("/d")
            .arg("/c")
            .arg(command)
    }

    /// A shell that ends after a second one started ping in the background: cmd.exe, and Git Bash,
    /// whose runtime lets its programs leave a job that allows it.
    #[cfg(windows)]
    fn nested_background_pings() -> Vec<PtySessionOptions> {
        let mut shells = vec![cmd("cmd /d /c start /b ping -n 120 127.0.0.1")];
        match crate::tools::spawn::command_options(
            "bash -c 'ping -n 120 127.0.0.1 &'; true",
            None,
            &crate::settings::ShellPolicy::default(),
        ) {
            Ok(launch) => shells.push(launch.options),
            Err(error) => eprintln!("skipped for Git Bash: {error}"),
        }
        shells
    }

    /// A session whose shells have all ended while the ping they started prints on. The parent of ping
    /// is a second shell, so no walk from the first one finds it.
    #[cfg(windows)]
    fn orphaned_ping(
        options: &PtySessionOptions,
    ) -> PtyResult<(PipeFallbackSession, Receiver<Vec<u8>>)> {
        use winsafe::{HPROCESS, co};
        let (sender, output) = std::sync::mpsc::channel();
        let session = PipeFallbackSession::start(options, move |chunk| {
            let _ = sender.send(chunk.to_vec());
        })?;
        let shell = HPROCESS::OpenProcess(co::PROCESS::SYNCHRONIZE, false, session.pid())
            .expect("the shell");
        assert_eq!(
            shell.WaitForSingleObject(Some(20_000)),
            Ok(co::WAIT::OBJECT_0)
        );
        // The shell of Git Bash ends before its fork, which stays in every job, has become ping.
        output.recv_timeout(LIMIT).expect("ping prints");
        Ok((session, output))
    }

    /// The only processes left in the job of an [`orphaned_ping`].
    #[cfg(windows)]
    fn leftovers(session: &PipeFallbackSession) -> Vec<(u32, u64)> {
        let job = session.tree.job.as_ref().expect("a job");
        let pids = job.0.member_pids().into_iter();
        pids.filter_map(|pid| u32::try_from(pid).ok())
            .filter_map(|pid| Some((pid, maho_pty::creation_time(pid)?)))
            .collect()
    }

    #[cfg(windows)]
    #[test]
    fn a_session_that_is_dropped_leaves_what_its_shell_started() -> PtyResult<()> {
        for shell in nested_background_pings() {
            let (session, output) = orphaned_ping(&shell)?;
            let left = leftovers(&session);
            assert!(!left.is_empty(), "ping left the job of {}", shell.command);

            drop(session);

            // More than what was on its way: ping prints once a second.
            while output.try_recv().is_ok() {}
            for _ in 0..3 {
                output.recv_timeout(LIMIT).expect("ping prints on");
            }
            for (pid, created) in left {
                maho_pty::terminate_process_tree(pid, created, &mut Vec::new())?;
            }
        }
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn a_kill_without_a_job_does_not_claim_to_have_reached_everything() -> PtyResult<()> {
        let (mut session, _output) =
            orphaned_ping(&cmd("cmd /d /c start /b ping -n 120 127.0.0.1"))?;
        let left = leftovers(&session);
        session.tree.job = None;
        assert!(!session.kill_may_have_missed(), "nothing was killed yet");

        session.kill("SIGKILL")?;

        assert!(session.kill_may_have_missed());
        for (pid, created) in left {
            maho_pty::terminate_process_tree(pid, created, &mut Vec::new())?;
        }
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn a_kill_ends_what_was_started_in_the_background_of_ended_shells() -> PtyResult<()> {
        for shell in nested_background_pings() {
            let (mut session, _output) = orphaned_ping(&shell)?;
            let exit = exit_of(&mut session)?;
            assert!(exit.try_recv().is_err(), "ping holds the output");

            session.kill("SIGKILL")?;

            let exit = exit
                .recv_timeout(LIMIT)
                .unwrap_or_else(|_| panic!("ping outlived the kill of {}", shell.command))?;
            assert!(exit.cancelled);
            assert!(!session.kill_may_have_missed());
        }
        Ok(())
    }

    /// The first session gets the job of the second, so its own processes are outside of it.
    #[cfg(windows)]
    #[test]
    fn a_kill_ends_the_job_and_what_is_outside_of_it() -> PtyResult<()> {
        let start = || PipeFallbackSession::start(&cmd("ping -n 120 127.0.0.1"), |_| {});
        let (mut outside, mut inside) = (start()?, start()?);
        outside.tree.job = inside.tree.job.clone();
        let exits = [exit_of(&mut outside)?, exit_of(&mut inside)?];

        outside.kill("SIGKILL")?;

        for (exit, which) in exits.iter().zip(["outside of the job", "in the job"]) {
            exit.recv_timeout(LIMIT)
                .unwrap_or_else(|_| panic!("the process {which} outlived the kill"))?;
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    /// The shell is gone and a child of another user (sudo) holds the pipes: no test can start one.
    #[test]
    fn a_group_that_refuses_is_an_error_after_its_leader_is_gone() {
        use nix::errno::Errno::{EPERM, ESRCH};
        let refusal = if cfg!(target_os = "macos") {
            Ok("direct")
        } else {
            Err(EPERM)
        };
        for (group, direct, expected) in [
            (Ok(()), Err(ESRCH), Ok("group")),
            (Err(ESRCH), Ok(()), Ok("direct")),
            (Err(ESRCH), Err(ESRCH), Ok("direct")),
            (Err(EPERM), Err(ESRCH), refusal),
            (Err(EPERM), Err(EPERM), Err(EPERM)),
        ] {
            assert_eq!(
                signalled(group, || direct),
                expected,
                "{group:?} {direct:?}"
            );
        }
    }
    #[test]
    fn forced_flag_values() {
        assert!(should_use_pipe_fallback(Some("1")));
        assert!(should_use_pipe_fallback(Some("true")));
        assert!(!should_use_pipe_fallback(Some("0")));
        assert!(!should_use_pipe_fallback(None));
    }
    /// What the command printed, once it has exited.
    fn output_of(options: &PtySessionOptions) -> PtyResult<String> {
        let (sender, receiver) = std::sync::mpsc::channel::<Vec<u8>>();
        let mut session = PipeFallbackSession::start(options, move |chunk| {
            let _ = sender.send(chunk.to_vec());
        })?;
        session
            .wait_in_background()?
            .join()
            .map_err(|_| PtyError::from(std::io::Error::other("waiter panicked")))??;
        let output = receiver.try_iter().flatten().collect();
        Ok(String::from_utf8(output).map_err(std::io::Error::other)?)
    }
    #[test]
    fn an_exact_env_holds_nothing_from_this_process() -> PtyResult<()> {
        assert!(std::env::var_os("HOME").is_some());
        let options = PtySessionOptions::new("/bin/sh")
            .arg("-c")
            .arg("printf '%s|%s' \"$KEPT\" \"${HOME-unset}\"")
            .env("KEPT", "yes")
            .exact_env();
        assert_eq!(output_of(&options)?, "yes|unset");
        Ok(())
    }
    #[test]
    fn the_shell_policy_scrubs_a_pipe_session() -> std::io::Result<()> {
        let mut policy = crate::shared::test_secret_policy();
        for (passthrough, expected) in [
            (vec![], "[]"),
            (vec!["MAHO_FAKE_TOKEN".to_owned()], "[leaked]"),
        ] {
            policy.env_passthrough = Some(passthrough);
            let launch = crate::tools::spawn::command_options(
                "printf '[%s]' \"$MAHO_FAKE_TOKEN\"",
                None,
                &policy,
            )?;
            let output = output_of(&launch.options).map_err(std::io::Error::other)?;
            assert_eq!(output, expected);
        }
        Ok(())
    }
    #[test]
    fn a_value_that_is_not_utf8_reaches_a_pipe_session_unless_its_name_is_scrubbed()
    -> std::io::Result<()> {
        use maho_support::test_env::{has_not_utf8_variables, report_command};
        if !has_not_utf8_variables(concat!(
            module_path!(),
            "::a_value_that_is_not_utf8_reaches_a_pipe_session_unless_its_name_is_scrubbed"
        )) {
            return Ok(());
        }
        let launch = crate::tools::spawn::command_options(
            &report_command("DATA", "DB_PASSWORD"),
            None,
            &crate::settings::ShellPolicy::default(),
        )?;
        let output = output_of(&launch.options).map_err(std::io::Error::other)?;
        assert_eq!(output, "data|none");
        Ok(())
    }
    #[test]
    fn a_deleted_cwd_is_named_like_the_terminal_names_it() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let gone = dir.path().join("gone");
        let options = PtySessionOptions::new("/bin/sh")
            .arg("-c")
            .arg("pwd")
            .cwd(&gone);
        assert_eq!(
            output_of(&options).map_err(|error| error.to_string()),
            Err(format!(
                "Working directory does not exist: {}\nCannot execute bash commands.",
                gone.display()
            ))
        );
        Ok(())
    }
    #[test]
    fn pipes_stdin_and_output_then_settles_after_exit() -> PtyResult<()> {
        let (sender, receiver) = std::sync::mpsc::channel::<Vec<u8>>();
        let mut session = PipeFallbackSession::start(
            &PtySessionOptions::new("/bin/sh")
                .arg("-c")
                .arg("read value; printf 'got:%s' \"$value\"; printf 'err' >&2"),
            move |chunk| {
                let _ = sender.send(chunk.to_vec());
            },
        )?;
        session.write(b"hi\n")?;
        assert!(session.resize(10, 10).is_err());
        let exit = session
            .wait_in_background()?
            .join()
            .map_err(|_| PtyError::from(std::io::Error::other("waiter panicked")))??;
        assert_eq!(
            exit,
            PtyExit {
                exit_code: Some(0),
                cancelled: false,
                timed_out: false
            }
        );
        let output = String::from_utf8(receiver.try_iter().flatten().collect())
            .map_err(std::io::Error::other)?;
        assert!(output.contains("got:hi"));
        assert!(output.contains("err"));
        assert!(session.write(b"late").is_err());
        Ok(())
    }
}
