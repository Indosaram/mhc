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
    fn launch(&self, spec: &maho_gateway::threads::LaunchSpec) -> Result<Option<String>, String> {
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
                Ok(handle) => return Ok(Some(handle.id)),
                Err(error) => maho_ext_api::diagnostic(&format!(
                    "gateway: cannot open a pane ({error}); starting the session headless"
                )),
            }
        }
        launch_headless(&exe, &session_args, spec, &env_pairs).map(|()| None)
    }
}

#[cfg(unix)]
fn launch_headless(
    exe: &std::path::Path,
    session_args: &[String],
    spec: &maho_gateway::threads::LaunchSpec,
    env_pairs: &[(&str, String)],
) -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    // The FIFO is opened read-write by the shell before it execs mhc, so mhc holds a writer of
    // its own stdin and never sees end of file; no helper process outlives the session.
    let mut command = std::process::Command::new("/bin/sh");
    command
        .arg("-c")
        .arg(r#"p="$(mktemp -u)" && mkfifo "$p" && exec 3<>"$p" && rm -f "$p" && exec "$@" <&3"#)
        .arg("sh")
        .arg(exe)
        .args(["--mode", "rpc"])
        .args(session_args)
        .current_dir(&spec.cwd)
        .envs(env_pairs.iter().map(|(key, value)| (*key, value.as_str())))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0);
    let mut child = command
        .spawn()
        .map_err(|error| format!("cannot start a headless session: {error}"))?;
    std::thread::Builder::new()
        .name("mhc-thread-reaper".into())
        .spawn(move || {
            let _ = child.wait();
        })
        .map_err(|error| format!("cannot watch the headless session: {error}"))?;
    Ok(())
}

#[cfg(not(unix))]
fn launch_headless(
    _exe: &std::path::Path,
    _session_args: &[String],
    _spec: &maho_gateway::threads::LaunchSpec,
    _env_pairs: &[(&str, String)],
) -> Result<(), String> {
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
}
