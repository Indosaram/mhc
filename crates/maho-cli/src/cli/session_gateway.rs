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
/// opened (`maho-team` pane backends), otherwise headless in RPC mode with a stdin that never
/// reaches end of file, so the session lives until it is closed through the gateway.
#[derive(Debug)]
pub struct ProcessLauncher;

impl maho_gateway::threads::SessionLauncher for ProcessLauncher {
    fn launch(
        &self,
        spec: &maho_gateway::threads::LaunchSpec,
    ) -> Result<maho_gateway::threads::Launched, String> {
        let exe = std::env::current_exe()
            .map_err(|error| format!("cannot locate the mhc executable: {error}"))?;
        let mut session_args: Vec<String> = Vec::new();
        if let Some(file) = &spec.session_file {
            session_args.push("--session".to_owned());
            session_args.push(file.to_string_lossy().into_owned());
        }
        let env_pairs = [
            (maho_gateway::threads::BOOT_ENV, spec.boot.clone()),
            (
                maho_gateway::store::DIR_ENV,
                spec.store_root.to_string_lossy().into_owned(),
            ),
        ];
        let settings = maho_team::PaneSettings::from_process_env();
        if let Some(backend) = maho_team::detect(&settings, &|key| std::env::var(key).ok()) {
            let mut command = vec!["env".to_owned()];
            command.extend(
                env_pairs
                    .iter()
                    .map(|(key, value)| format!("{key}={value}")),
            );
            command.push(exe.to_string_lossy().into_owned());
            command.extend(session_args.iter().cloned());
            let request = maho_team::PaneRequest {
                title: "mhc session".to_owned(),
                cwd: spec.cwd.clone(),
                command,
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
        let mut args = vec!["--mode".to_owned(), "rpc".to_owned()];
        args.extend(session_args);
        let session = launch_headless(&exe, &args, &spec.cwd, &env_pairs)?;
        Ok(maho_gateway::threads::Launched {
            pane: None,
            abort: Box::new(move || session.stop()),
        })
    }
}

/// A session started without a pane, in its own process group.
#[cfg(unix)]
struct Headless {
    pid: u32,
    /// Set by the reaper thread right after it has waited for the process.
    exited: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
}

#[cfg(unix)]
impl Headless {
    /// Kills the session's process group unless the process has already been reaped. The reaper
    /// marks the exit immediately after reaping, far too soon for the group id to be reused.
    fn stop(&self) -> Result<(), String> {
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

    /// Whether the process exits within `limit`.
    #[cfg(test)]
    fn wait_exit(&self, limit: std::time::Duration) -> bool {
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

#[cfg(unix)]
fn launch_headless(
    program: &std::path::Path,
    args: &[String],
    cwd: &std::path::Path,
    env_pairs: &[(&str, String)],
) -> Result<Headless, String> {
    use std::os::unix::process::CommandExt;
    // The FIFO is opened read-write by the shell before it execs mhc, so mhc holds a writer of
    // its own stdin and never sees end of file; no helper process outlives the session.
    let mut command = std::process::Command::new("/bin/sh");
    command
        .arg("-c")
        .arg(r#"p="$(mktemp -u)" && mkfifo "$p" && exec 3<>"$p" && rm -f "$p" && exec "$@" <&3"#)
        .arg("sh")
        .arg(program)
        .args(args)
        .current_dir(cwd)
        .envs(env_pairs.iter().map(|(key, value)| (*key, value.as_str())))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0);
    let mut child = command
        .spawn()
        .map_err(|error| format!("cannot start a headless session: {error}"))?;
    let session = Headless {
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
        let stopped = session.stop();
        return Err(match stopped {
            Ok(()) => format!("cannot watch the headless session, so it was stopped: {error}"),
            Err(stop) => format!("cannot watch the headless session ({error}); {stop}"),
        });
    }
    Ok(session)
}

#[cfg(not(unix))]
struct Headless;

#[cfg(not(unix))]
impl Headless {
    fn stop(&self) -> Result<(), String> {
        Ok(())
    }
}

#[cfg(not(unix))]
fn launch_headless(
    _program: &std::path::Path,
    _args: &[String],
    _cwd: &std::path::Path,
    _env_pairs: &[(&str, String)],
) -> Result<Headless, String> {
    Err("no terminal multiplexer pane is available, and headless sessions need a Unix host".into())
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
    #[test]
    fn the_store_lives_under_the_agent_dir_by_default() {
        if std::env::var_os(maho_gateway::store::DIR_ENV).is_none() {
            assert!(super::store().root().ends_with("gateway"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn given_a_headless_session_when_it_is_stopped_then_its_process_exits() {
        // `cat` reads the never-ending stdin the launcher gives it, like an idle session.
        let session =
            super::launch_headless(std::path::Path::new("cat"), &[], &std::env::temp_dir(), &[])
                .expect("started");
        session.stop().expect("stopped");
        assert!(session.wait_exit(std::time::Duration::from_secs(10)));
        session
            .stop()
            .expect("stopping an exited session is a no-op");
    }
}
