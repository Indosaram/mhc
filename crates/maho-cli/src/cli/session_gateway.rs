//! The session gateway from `maho-gateway`
//! (docs/cleanroom/specs/gateway.md), mounted as `<builtin:gateway>`. Long-lived sessions (TUI,
//! RPC, app server) register in `<agent dir>/gateway` (or `$MAHO_GATEWAY_DIR`) and receive
//! messages from their inbox as `session_control_delivery` messages; every session gets the
//! `session_list` / `session_send` tools. Also runs `mhc gateway list|send` from the shell.
//! `MAHO_GATEWAY=0` or `gateway.enabled: false` turns it off. The `omo` build does not mount this.

use std::path::PathBuf;

/// The store root of this process.
pub fn store() -> maho_gateway::Store {
    maho_gateway::Store::new(maho_gateway::default_root(
        &PathBuf::from(maho_core::config::get_agent_dir()),
        &|key| std::env::var(key).ok(),
    ))
}

/// The gateway extension; its store root follows each session's agent dir. `thread_create` and
/// `thread_handoff` start sessions through [`ProcessLauncher`].
pub fn extension() -> maho_gateway::GatewayExtension {
    maho_gateway::GatewayExtension {
        launcher: Some(std::sync::Arc::new(ProcessLauncher)),
        ..maho_gateway::GatewayExtension::default()
    }
}

/// Starts long-lived mhc sessions for the thread tools: in a new tmux/cmux pane when one can be
/// opened (`maho-team` pane backends), otherwise headless in RPC mode, where the session lives until
/// it is closed through the gateway.
#[derive(Debug)]
pub struct ProcessLauncher;

impl maho_gateway::threads::SessionLauncher for ProcessLauncher {
    fn launch(
        &self,
        spec: &maho_gateway::threads::LaunchSpec,
    ) -> Result<maho_gateway::threads::Launched, String> {
        let exe = std::env::current_exe()
            .map_err(|error| format!("cannot locate the mhc executable: {error}"))?;
        let settings = maho_team::PaneSettings::from_process_env();
        if let Some(backend) = maho_team::detect(&settings, &|key| std::env::var(key).ok()) {
            let request = maho_team::PaneRequest {
                title: "mhc session".to_owned(),
                cwd: spec.cwd.clone(),
                command: pane_command(&exe, spec),
                placement: settings.placement,
                anchor: None,
                first: true,
            };
            match backend.open(&request) {
                Ok(handle) => {
                    return Ok(maho_gateway::threads::Launched {
                        pane: Some(handle.id.clone()),
                        abort: Box::new(move || backend.close(&handle)),
                    });
                }
                Err(error) => maho_ext_api::diagnostic(&format!(
                    "gateway: cannot open a pane ({error}); starting the session headless"
                )),
            }
        }
        let session = launch_headless(&exe, spec)?;
        Ok(maho_gateway::threads::Launched {
            pane: None,
            abort: Box::new(move || session.stop()),
        })
    }
}

/// The variables a started session reads its boot token and gateway store from.
fn launch_env(spec: &maho_gateway::threads::LaunchSpec) -> [(&'static str, String); 2] {
    [
        (maho_gateway::threads::BOOT_ENV, spec.boot.clone()),
        (
            maho_gateway::store::DIR_ENV,
            spec.store_root.to_string_lossy().into_owned(),
        ),
    ]
}

/// The mhc arguments of a started session: the calling session's permission mode, then the
/// session file to reopen, if any.
fn session_args(spec: &maho_gateway::threads::LaunchSpec) -> Vec<String> {
    let mut args = spec.permissions.args();
    if let Some(file) = &spec.session_file {
        args.push("--session".to_owned());
        args.push(file.to_string_lossy().into_owned());
    }
    args
}

/// The command run in a new pane: `env` sets the launch variables, then mhc starts interactive.
fn pane_command(exe: &std::path::Path, spec: &maho_gateway::threads::LaunchSpec) -> Vec<String> {
    let mut command = vec!["env".to_owned()];
    command.extend(
        launch_env(spec)
            .iter()
            .map(|(key, value)| format!("{key}={value}")),
    );
    command.push(exe.to_string_lossy().into_owned());
    command.extend(session_args(spec));
    command
}

/// The arguments of a headless session, which runs in RPC mode.
fn headless_args(spec: &maho_gateway::threads::LaunchSpec) -> Vec<String> {
    let mut args = vec!["--mode".to_owned(), "rpc".to_owned()];
    args.extend(session_args(spec));
    args
}

/// Set for a headless session, whose standard input is at its end from the start: RPC mode then
/// serves until the session is closed. Startup removes it, so no child of the session inherits it.
pub const HEADLESS_ENV: &str = "MAHO_GATEWAY_HEADLESS";

/// What the end of the standard input means for a process started with `env`.
pub fn input_end(env: &std::collections::HashMap<String, String>) -> maho_rpc::rpc_mode::InputEnd {
    if env.get(HEADLESS_ENV).is_some_and(|value| value == "1") {
        maho_rpc::rpc_mode::InputEnd::KeepServing
    } else {
        maho_rpc::rpc_mode::InputEnd::Exit
    }
}

/// How long [`HeadlessSession::stop`] waits for the ended process to be gone.
const STOP_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Starts `program`, an mhc executable, as the session `spec` describes, without a pane.
///
/// # Errors
/// The process could not be started, or could not be identified and was stopped again.
pub fn launch_headless(
    program: &std::path::Path,
    spec: &maho_gateway::threads::LaunchSpec,
) -> Result<HeadlessSession, String> {
    let mut command = std::process::Command::new(program);
    command
        .args(headless_args(spec))
        .current_dir(&spec.cwd)
        .envs(launch_env(spec))
        .env(HEADLESS_ENV, "1");
    HeadlessSession::start(command)
}

/// A session process without a pane. It has no standard streams, and it outlives the terminal of
/// the process that started it.
#[cfg(unix)]
#[derive(Debug)]
pub struct HeadlessSession {
    pid: u32,
    /// Set by the reaper thread right after it has waited for the process.
    exited: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
}

#[cfg(unix)]
impl HeadlessSession {
    fn start(mut command: std::process::Command) -> Result<Self, String> {
        use std::os::unix::process::CommandExt;
        let mut child = command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .process_group(0)
            .spawn()
            .map_err(|error| format!("cannot start a headless session: {error}"))?;
        let session = Self {
            pid: child.id(),
            exited: std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new())),
        };
        let marker = std::sync::Arc::clone(&session.exited);
        let reaper = std::thread::Builder::new()
            .name("mhc-thread-reaper".into())
            .spawn(move || {
                let _ = child.wait();
                let (lock, signal) = &*marker;
                *lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
                signal.notify_all();
            });
        if let Err(error) = reaper {
            // Nobody reaps the process now, so its end cannot be awaited.
            return Err(match session.kill() {
                Ok(()) => format!("cannot watch the headless session, so it was stopped: {error}"),
                Err(stop) => format!("cannot watch the headless session ({error}); {stop}"),
            });
        }
        Ok(session)
    }

    /// Kills the session's process group unless the process has already been reaped. The reaper
    /// marks the exit immediately after reaping, far too soon for the group id to be reused.
    fn kill(&self) -> Result<(), String> {
        let exited = self
            .exited
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *exited {
            return Ok(());
        }
        let group = i32::try_from(self.pid)
            .map_err(|_| format!("process id {} is out of range", self.pid))?;
        match nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(group),
            nix::sys::signal::Signal::SIGKILL,
        ) {
            Ok(()) | Err(nix::errno::Errno::ESRCH) => Ok(()),
            Err(error) => Err(format!("cannot stop the headless session: {error}")),
        }
    }

    /// Ends the session with every process of its group; a session that has ended is left alone.
    ///
    /// # Errors
    /// The process could not be ended.
    pub fn stop(&self) -> Result<(), String> {
        self.kill()?;
        if self.wait_exit(STOP_WAIT) {
            Ok(())
        } else {
            Err(still_running(self.pid))
        }
    }

    /// Whether the process ends within `limit`.
    pub fn wait_exit(&self, limit: std::time::Duration) -> bool {
        let (lock, signal) = &*self.exited;
        let guard = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (guard, _) = signal
            .wait_timeout_while(guard, limit, |exited| !*exited)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard
    }
}

/// A session process without a pane. It has a hidden console and no standard streams, and it outlives
/// the console of the process that started it.
#[cfg(windows)]
#[derive(Debug)]
pub struct HeadlessSession {
    pid: u32,
    /// The start token of [`maho_support::process_probe`]: a later process may get the same pid.
    start: String,
}

#[cfg(windows)]
impl HeadlessSession {
    fn start(mut command: std::process::Command) -> Result<Self, String> {
        use maho_support::process_probe::{ProcessProbe, probe};
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        // A console of its own that nobody sees. The programs the session starts share it; without any
        // console each of them would open a window.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut child = command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW)
            .spawn()
            .map_err(|error| format!("cannot start a headless session: {error}"))?;
        // `child` holds the process open, so its pid cannot be reused before this answer.
        match probe(child.id()) {
            ProcessProbe::Alive {
                start: Some(start), ..
            } => Ok(Self {
                pid: child.id(),
                start,
            }),
            ProcessProbe::Dead => Err("the headless session ended at once".to_owned()),
            ProcessProbe::Alive { start: None, .. } | ProcessProbe::Unknown => {
                // Without its start the process could not be stopped safely later.
                Err(match child.kill() {
                    Ok(()) => "cannot identify the headless session, so it was stopped".to_owned(),
                    Err(error) => format!(
                        "cannot identify the headless session (process {}), and stopping it failed: {error}",
                        child.id()
                    ),
                })
            }
        }
    }

    /// The process of this session, or `None` once it has ended. While the handle is open, no other
    /// process gets the pid.
    fn open(&self) -> Result<Option<winsafe::guard::CloseHandleGuard<winsafe::HPROCESS>>, String> {
        use winsafe::{HPROCESS, co};
        match HPROCESS::OpenProcess(co::PROCESS::SYNCHRONIZE, false, self.pid) {
            Ok(process) => {
                is_same_process(&self.start, &maho_support::process_probe::probe(self.pid))
                    .map(|same| same.then_some(process))
            }
            // No process has this pid.
            Err(co::ERROR::INVALID_PARAMETER) => Ok(None),
            Err(error) => Err(format!("cannot open the headless session: {error}")),
        }
    }

    /// Ends the session with every process it started; a session that has ended is left alone, and
    /// so is another process that got its pid.
    ///
    /// # Errors
    /// The process could not be identified or ended.
    pub fn stop(&self) -> Result<(), String> {
        let Some(process) = self.open()? else {
            return Ok(());
        };
        maho_agent::harness::env::windows_process_tree::kill_known_tree(self.pid);
        if ends_within(&process, STOP_WAIT) {
            Ok(())
        } else {
            Err(still_running(self.pid))
        }
    }

    /// Whether the process ends within `limit`.
    pub fn wait_exit(&self, limit: std::time::Duration) -> bool {
        match self.open() {
            Ok(Some(process)) => ends_within(&process, limit),
            Ok(None) => true,
            Err(_) => false,
        }
    }
}

#[cfg(windows)]
fn ends_within(process: &winsafe::HPROCESS, limit: std::time::Duration) -> bool {
    // The largest value means "without limit" to Windows.
    let millis = u32::try_from(limit.as_millis()).unwrap_or(u32::MAX - 1);
    process.WaitForSingleObject(Some(millis)) == Ok(winsafe::co::WAIT::OBJECT_0)
}

/// Whether `probed` is still the process whose start token was `recorded`.
#[cfg(any(windows, test))]
fn is_same_process(
    recorded: &str,
    probed: &maho_support::process_probe::ProcessProbe,
) -> Result<bool, String> {
    use maho_support::process_probe::ProcessProbe;
    match probed {
        ProcessProbe::Dead => Ok(false),
        ProcessProbe::Alive {
            start: Some(start), ..
        } => Ok(start == recorded),
        ProcessProbe::Alive { start: None, .. } | ProcessProbe::Unknown => {
            Err("cannot tell whether the headless session still runs".to_owned())
        }
    }
}

fn still_running(pid: u32) -> String {
    format!("the headless session (process {pid}) is still running")
}

/// `mhc gateway ...`; returns the exit code.
pub fn run_gateway_command(args: &[String]) -> i32 {
    let output = maho_gateway::cli::run(args, &store(), &|key| std::env::var(key).ok());
    if !output.stdout.is_empty() {
        maho_core::output_guard::maho_write_stdout(&format!("{}\n", output.stdout.trim_end()));
    }
    if !output.stderr.is_empty() {
        maho_core::output_guard::maho_write_stderr(&format!("{}\n", output.stderr.trim_end()));
    }
    output.code
}

#[cfg(test)]
mod tests {
    use maho_ext_api::ChildPermissions;
    use maho_gateway::threads::LaunchSpec;
    use std::path::{Path, PathBuf};

    fn spec(permissions: ChildPermissions, session_file: Option<&str>) -> LaunchSpec {
        LaunchSpec {
            cwd: PathBuf::from("/work"),
            boot: "token".to_owned(),
            store_root: PathBuf::from("/gateway"),
            session_file: session_file.map(PathBuf::from),
            permissions,
        }
    }

    fn restricted() -> ChildPermissions {
        ChildPermissions {
            preset: Some("read-only".to_owned()),
            rules: Some("bash=deny".to_owned()),
            exclude_tools: vec!["computer".to_owned(), "bash".to_owned()],
            ..ChildPermissions::default()
        }
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn given_a_caller_permission_mode_when_a_pane_session_starts_then_its_command_carries_it() {
        let spec = spec(restricted(), Some("/s/old.jsonl"));
        assert_eq!(
            super::pane_command(Path::new("/bin/mhc"), &spec),
            strings(&[
                "env",
                "MAHO_GATEWAY_BOOT=token",
                "MAHO_GATEWAY_DIR=/gateway",
                "/bin/mhc",
                "--exclude-tools",
                "computer,bash",
                "--permission-preset",
                "read-only",
                "--permission",
                "bash=deny",
                "--session",
                "/s/old.jsonl",
            ])
        );
    }

    #[test]
    fn given_no_caller_permission_mode_when_a_pane_session_starts_then_no_flags_are_added() {
        let spec = spec(ChildPermissions::default(), None);
        assert_eq!(
            super::pane_command(Path::new("/bin/mhc"), &spec),
            strings(&[
                "env",
                "MAHO_GATEWAY_BOOT=token",
                "MAHO_GATEWAY_DIR=/gateway",
                "/bin/mhc",
            ])
        );
    }

    #[test]
    fn given_a_caller_permission_mode_when_a_headless_session_starts_then_its_args_carry_it() {
        let spec = spec(restricted(), None);
        assert_eq!(
            super::headless_args(&spec),
            strings(&[
                "--mode",
                "rpc",
                "--exclude-tools",
                "computer,bash",
                "--permission-preset",
                "read-only",
                "--permission",
                "bash=deny",
            ])
        );
        assert_eq!(
            super::launch_env(&spec),
            [
                ("MAHO_GATEWAY_BOOT", "token".to_owned()),
                ("MAHO_GATEWAY_DIR", "/gateway".to_owned()),
            ]
        );
    }

    #[test]
    fn given_no_caller_permission_mode_when_a_headless_session_starts_then_no_flags_are_added() {
        let spec = spec(ChildPermissions::default(), Some("/s/old.jsonl"));
        assert_eq!(
            super::headless_args(&spec),
            strings(&["--mode", "rpc", "--session", "/s/old.jsonl"])
        );
    }

    #[test]
    fn the_store_lives_under_the_agent_dir_by_default() {
        if std::env::var_os(maho_gateway::store::DIR_ENV).is_none() {
            assert!(super::store().root().ends_with("gateway"));
        }
    }

    #[test]
    fn only_a_headless_session_serves_after_its_input_ended() {
        use maho_rpc::rpc_mode::InputEnd;
        let env = |value: &str| {
            std::collections::HashMap::from([(super::HEADLESS_ENV.to_owned(), value.to_owned())])
        };
        assert_eq!(super::input_end(&env("1")), InputEnd::KeepServing);
        assert_eq!(super::input_end(&env("0")), InputEnd::Exit);
        assert_eq!(super::input_end(&Default::default()), InputEnd::Exit);
    }

    #[test]
    fn a_process_is_the_recorded_one_only_with_the_same_start() {
        use maho_support::process_probe::ProcessProbe;
        let alive = |start: Option<&str>| ProcessProbe::Alive {
            start: start.map(str::to_owned),
            started_ms: None,
        };
        assert_eq!(super::is_same_process("7", &alive(Some("7"))), Ok(true));
        assert_eq!(super::is_same_process("7", &alive(Some("8"))), Ok(false));
        assert_eq!(super::is_same_process("7", &ProcessProbe::Dead), Ok(false));
        assert!(super::is_same_process("7", &alive(None)).is_err());
        assert!(super::is_same_process("7", &ProcessProbe::Unknown).is_err());
    }

    /// A session of a system program that runs for a minute without reading its input.
    fn idle_session() -> super::HeadlessSession {
        #[cfg(unix)]
        let command = {
            let mut command = std::process::Command::new("sleep");
            command.arg("60");
            command
        };
        #[cfg(windows)]
        let command = {
            let mut command = std::process::Command::new("ping.exe");
            command.args(["-n", "60", "127.0.0.1"]);
            command
        };
        super::HeadlessSession::start(command).expect("started")
    }

    #[test]
    fn given_a_headless_session_when_it_is_stopped_then_its_process_exits() {
        let session = idle_session();
        assert!(!session.wait_exit(std::time::Duration::ZERO));
        session.stop().expect("stopped");
        assert!(session.wait_exit(std::time::Duration::ZERO));
        session
            .stop()
            .expect("stopping an exited session is a no-op");
    }

    #[cfg(windows)]
    #[test]
    fn given_a_process_with_another_start_when_the_session_is_stopped_then_nothing_is_killed() {
        let running = idle_session();
        let ended = super::HeadlessSession {
            pid: running.pid,
            start: "1".to_owned(),
        };
        let stopped = ended.stop();
        let survived = !running.wait_exit(std::time::Duration::ZERO);
        running.stop().expect("stopped");
        assert_eq!(stopped, Ok(()));
        assert!(survived);
    }
}
