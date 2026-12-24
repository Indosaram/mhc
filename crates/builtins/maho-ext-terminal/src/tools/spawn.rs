use crate::settings::ShellPolicy;
use maho_pty::{PtyExit, PtySessionOptions};
use maho_tools::bash_sandbox::{BashSandboxMode, prepare_dirs, wrap_argv};
use maho_tools::definition::ToolError;
use maho_tools::shell::{MSYS_LOGIN_SHELL_ENV, ShellConfig, ShellKind};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// Handle returned by a session-spawn attestation hook (`senpi#6972`): `recorded` resolves once
/// the pid is attested to the session; `release` drops the attestation on exit.
pub struct SpawnAttestationHandle {
    pub recorded: Pin<Box<dyn Future<Output = ()> + Send>>,
    pub release: Box<dyn FnOnce() + Send>,
}

pub type SpawnAttestFn = dyn Fn(&str, u32) -> SpawnAttestationHandle + Send + Sync;

/// Optional attestation hook invocation used when spawning commands for a known `session_id`.
/// No-op when `attest` or `session_id` or `pid` is `None`.
pub async fn maybe_attest_spawn(
    session_id: Option<&str>,
    pid: Option<u32>,
    attest: Option<&Arc<SpawnAttestFn>>,
) -> Option<Box<dyn FnOnce() + Send>> {
    let (session_id, pid, attest) = (session_id?, pid?, attest?);
    let handle = attest(session_id, pid);
    handle.recorded.await;
    Some(handle.release)
}
/// A command ready to start.
pub struct ShellLaunch {
    pub options: PtySessionOptions,
    /// The shell that runs the command; `options.command` can be a sandbox around it.
    pub shell: String,
    /// Written once the session has started, for a shell that takes no command argument.
    pub stdin: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TargetOs {
    Linux,
    MacOs,
    Windows,
}

impl TargetOs {
    fn current() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::MacOs
        } else {
            Self::Linux
        }
    }
}

/// `spawnCommandSession`: the policy picks the shell with its kind-specific arguments, the
/// environment (`ctx.getEnv()`) and the sandbox. Variables the caller adds to `options` later
/// override this environment, which is otherwise all the command sees.
pub fn command_options(
    command: &str,
    cwd: Option<&Path>,
    policy: &ShellPolicy,
) -> std::io::Result<ShellLaunch> {
    let non_utf8_env = policy.non_utf8_env();
    command_options_with_env(command, cwd, policy, (policy.shell_env)(), non_utf8_env)
}

/// [`command_options`] from an environment that was built elsewhere: its text variables, and the ones
/// whose value is not UTF-8.
pub fn command_options_with_env(
    command: &str,
    cwd: Option<&Path>,
    policy: &ShellPolicy,
    env: BTreeMap<String, String>,
    non_utf8_env: Vec<(String, OsString)>,
) -> std::io::Result<ShellLaunch> {
    let shell = maho_tools::shell::get_shell_config(policy.shell_path.as_deref())
        .map_err(std::io::Error::other)?;
    let mut launch = launch_for(command, cwd, policy, env, shell, TargetOs::current())?;
    launch.options.non_utf8_env = non_utf8_env;
    Ok(launch)
}

fn launch_for(
    command: &str,
    cwd: Option<&Path>,
    policy: &ShellPolicy,
    mut env: BTreeMap<String, String>,
    shell: ShellConfig,
    os: TargetOs,
) -> std::io::Result<ShellLaunch> {
    if let Some(error) = &policy.load_error {
        return Err(std::io::Error::other(format!(
            "No command was run: the settings that say how commands are confined could not be loaded ({error}). Fix this and start a new session."
        )));
    }
    let stdin = (shell.command_transport == Some("stdin"))
        .then(|| maho_tools::shell::stdin_launch_script(command));
    let mut argv = vec![shell.shell.clone()];
    if stdin.is_some() {
        argv.extend(shell.args);
    } else {
        if os == TargetOs::Windows && shell.kind == Some(ShellKind::Bash) {
            argv.push("-lc".to_owned());
            for (key, value) in MSYS_LOGIN_SHELL_ENV {
                if !env.keys().any(|name| name.eq_ignore_ascii_case(key)) {
                    env.insert(key.to_owned(), value.to_owned());
                }
            }
        } else {
            argv.extend(shell.args);
        }
        argv.push(command.to_owned());
    }
    policy.scrub(&mut env);
    if policy.sandbox != BashSandboxMode::Off {
        argv = sandboxed(argv, cwd, policy, &mut env)?;
    }
    check_command_line(&argv, &env, os)?;
    if stdin.is_some() {
        // The Linux shell that reads the script passes the command on as one argument.
        check_command_line(&[command.to_owned()], &BTreeMap::new(), TargetOs::Linux)?;
    }

    let mut argv = argv.into_iter();
    let mut options = PtySessionOptions::new(argv.next().unwrap_or_default()).exact_env();
    options.args = argv.collect();
    options.env = env.into_iter().collect();
    options.cwd = cwd.map(Path::to_path_buf);
    Ok(ShellLaunch {
        options,
        shell: shell.shell,
        stdin,
    })
}

/// `argv` confined as the policy asks, or an error when it requires a sandbox and there is none.
fn sandboxed(
    argv: Vec<String>,
    cwd: Option<&Path>,
    policy: &ShellPolicy,
    env: &mut BTreeMap<String, String>,
) -> std::io::Result<Vec<String>> {
    let failed = |error: ToolError| std::io::Error::other(error.to_string());
    let agent_dir = policy.agent_dir.as_deref().ok_or_else(|| {
        std::io::Error::other("bashSandbox is enabled but no agent directory is configured")
    })?;
    let cwd = match cwd {
        Some(cwd) => cwd.to_path_buf(),
        None => std::env::current_dir()?,
    };
    let (private_tmp, writable) = prepare_dirs(agent_dir, &policy.session_id).map_err(failed)?;
    let wrapped = wrap_argv(
        argv,
        &cwd,
        policy.sandbox,
        &private_tmp,
        &writable,
        &*policy.find_tool,
    )
    .map_err(failed)?;
    if let Some(tmpdir) = wrapped.tmpdir {
        env.insert("TMPDIR".to_owned(), tmpdir);
    }
    if let Some(notice) = wrapped.notice
        && !policy.sandbox_warned.swap(true, Ordering::AcqRel)
    {
        maho_ext_api::diagnostic(&notice);
    }
    Ok(wrapped.argv)
}

/// How much of the system's limit on a new process's arguments `argv` takes: size, limit, unit.
fn command_line_size(
    argv: &[String],
    env: &BTreeMap<String, String>,
    os: TargetOs,
) -> (usize, usize, &'static str) {
    match os {
        // Each argument is limited, to 32 pages with its end mark.
        TargetOs::Linux => {
            let longest = argv.iter().map(String::len).max().unwrap_or_default();
            (longest, 128 * 1024 - 1, "bytes")
        }
        // Arguments and variables share 1 MiB, each with an end mark and a pointer. The part kept
        // free is for the session variables and the launch shim added later.
        TargetOs::MacOs => {
            let arguments = argv.iter().map(|argument| argument.len() + 9);
            let variables = env
                .iter()
                .map(|(name, value)| name.len() + value.len() + 10);
            let size = arguments.chain(variables).sum::<usize>();
            (size, 1024 * 1024 - 8 * 1024, "bytes")
        }
        // One command line with an end mark. Quoting can put a backslash before every quote and
        // backslash, and each argument gets two quotes and a space.
        TargetOs::Windows => {
            let quoted = |argument: &String| {
                let escaped = argument.matches(['"', '\\']).count();
                argument.encode_utf16().count() + escaped + 3
            };
            (argv.iter().map(quoted).sum(), 32_767 - 1, "characters")
        }
    }
}

fn check_command_line(
    argv: &[String],
    env: &BTreeMap<String, String>,
    os: TargetOs,
) -> std::io::Result<()> {
    let (size, limit, unit) = command_line_size(argv, env, os);
    if size <= limit {
        return Ok(());
    }
    Err(std::io::Error::other(format!(
        "Command is too long for this system ({size} {unit}, limit {limit}). Write it to a script file and run that file."
    )))
}

pub fn describe_exit(exit: Option<&PtyExit>) -> Option<String> {
    let exit = exit?;
    Some(if exit.timed_out {
        "timed_out".to_owned()
    } else if exit.cancelled {
        "killed".to_owned()
    } else if exit.exit_code == Some(0) {
        "completed".to_owned()
    } else if let Some(code) = exit.exit_code {
        format!("exited_{code}")
    } else {
        "exited".to_owned()
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    fn with_shell(path: &Path) -> ShellPolicy {
        ShellPolicy {
            shell_path: Some(path.to_string_lossy().into_owned()),
            ..Default::default()
        }
    }
    fn bash_config() -> ShellConfig {
        maho_tools::shell::shell_config_for_path("bash")
    }
    fn environment(names: &[&str]) -> BTreeMap<String, String> {
        names
            .iter()
            .map(|name| ((*name).to_owned(), "value".to_owned()))
            .collect()
    }
    fn names(launch: &ShellLaunch) -> Vec<&str> {
        launch
            .options
            .env
            .iter()
            .map(|(name, _)| name.as_str())
            .collect()
    }
    #[test]
    fn explicit_shell_kind_controls_arguments_and_missing_path_fails() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        for (name, args) in [
            ("cmd.exe", vec!["/c", "echo ready"]),
            ("pwsh", vec!["-NoProfile", "-Command", "echo ready"]),
            ("sh", vec!["-c", "echo ready"]),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, b"")?;
            let launch = command_options("echo ready", Some(dir.path()), &with_shell(&path))?;
            assert_eq!(launch.options.args, args);
            assert_eq!(launch.options.cwd.as_deref(), Some(dir.path()));
            assert_eq!(launch.shell, path.to_string_lossy());
            assert_eq!(launch.stdin, None);
        }
        assert!(
            command_options("echo ready", None, &with_shell(&dir.path().join("missing"))).is_err()
        );
        Ok(())
    }
    #[test]
    fn command_env_puts_the_agent_bin_dir_on_path() -> std::io::Result<()> {
        let options = command_options("echo ready", None, &ShellPolicy::default())?.options;
        let bin = maho_core::config::get_bin_dir();
        let delimiter = if cfg!(windows) { ';' } else { ':' };
        let path = options
            .env
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("path"))
            .map(|(_, value)| value.clone())
            .unwrap_or_default();
        assert!(path.split(delimiter).any(|entry| entry == bin));
        Ok(())
    }
    #[test]
    fn command_env_is_exact_and_drops_secrets_unless_the_settings_keep_them() -> std::io::Result<()>
    {
        let env = environment(&["GH_TOKEN", "OPENAI_API_KEY", "PATH", "SSH_AUTH_SOCK"]);
        for (env_passthrough, expected) in [
            (Some(vec![]), vec!["PATH", "SSH_AUTH_SOCK"]),
            (
                Some(vec!["GH_TOKEN".to_owned()]),
                vec!["GH_TOKEN", "PATH", "SSH_AUTH_SOCK"],
            ),
            (
                None,
                vec!["GH_TOKEN", "OPENAI_API_KEY", "PATH", "SSH_AUTH_SOCK"],
            ),
        ] {
            let policy = ShellPolicy {
                env_passthrough,
                ..Default::default()
            };
            let launch = launch_for(
                "true",
                None,
                &policy,
                env.clone(),
                bash_config(),
                TargetOs::Linux,
            )?;
            assert_eq!(names(&launch), expected);
            assert!(launch.options.exact_env);
        }
        Ok(())
    }
    #[test]
    fn legacy_wsl_bash_is_sent_a_launch_script_that_ends_with_the_command() -> std::io::Result<()> {
        let launch = launch_for(
            "echo ready",
            None,
            &ShellPolicy::default(),
            BTreeMap::new(),
            maho_tools::shell::shell_config_for_path("C:\\Windows\\System32\\bash.exe"),
            TargetOs::Windows,
        )?;
        assert_eq!(launch.options.args, ["-s"]);
        assert_eq!(
            launch.stdin,
            Some(maho_tools::shell::stdin_launch_script("echo ready"))
        );
        Ok(())
    }
    #[test]
    fn a_command_sent_to_wsl_is_held_to_the_linux_limit() {
        let launch = |length: usize| {
            launch_for(
                &"x".repeat(length),
                None,
                &ShellPolicy::default(),
                BTreeMap::new(),
                maho_tools::shell::shell_config_for_path("C:\\Windows\\System32\\bash.exe"),
                TargetOs::Windows,
            )
        };
        assert!(launch(131_071).is_ok());
        let refused = launch(131_072).err().map(|error| error.to_string());
        assert_eq!(
            refused.as_deref(),
            Some(
                "Command is too long for this system (131072 bytes, limit 131071). Write it to a script file and run that file."
            )
        );
    }
    #[test]
    fn windows_bash_logs_in_without_losing_the_directory_or_path() -> std::io::Result<()> {
        let launch = |env: BTreeMap<String, String>, os| {
            launch_for(
                "echo ready",
                None,
                &ShellPolicy::default(),
                env,
                bash_config(),
                os,
            )
        };
        let windows = launch(BTreeMap::new(), TargetOs::Windows)?;
        assert_eq!(windows.options.args, ["-lc", "echo ready"]);
        assert_eq!(
            windows.options.env,
            [
                ("CHERE_INVOKING".to_owned(), "1".to_owned()),
                ("MSYS2_PATH_TYPE".to_owned(), "inherit".to_owned())
            ]
        );
        let chosen = launch(environment(&["msys2_path_type"]), TargetOs::Windows)?;
        assert_eq!(names(&chosen), ["CHERE_INVOKING", "msys2_path_type"]);
        let linux = launch(BTreeMap::new(), TargetOs::Linux)?;
        assert_eq!(linux.options.args, ["-c", "echo ready"]);
        assert!(linux.options.env.is_empty());
        Ok(())
    }
    #[test]
    fn a_missing_sandbox_tool_refuses_or_runs_unwrapped_as_the_setting_says() -> std::io::Result<()>
    {
        let agent_dir = tempfile::tempdir()?;
        let policy = |sandbox| ShellPolicy {
            sandbox,
            agent_dir: Some(agent_dir.path().to_path_buf()),
            find_tool: Arc::new(|_| None),
            ..Default::default()
        };
        let launch = |policy: &ShellPolicy| {
            launch_for(
                "true",
                Some(agent_dir.path()),
                policy,
                BTreeMap::new(),
                bash_config(),
                TargetOs::Linux,
            )
        };
        let error = launch(&policy(BashSandboxMode::Required))
            .err()
            .map(|error| error.to_string())
            .unwrap_or_default();
        assert!(
            error.starts_with("bashSandbox is \"required\" but "),
            "{error}"
        );
        let auto = policy(BashSandboxMode::Auto);
        assert_eq!(launch(&auto)?.options.command, "bash");
        assert!(auto.sandbox_warned.load(Ordering::Acquire));
        Ok(())
    }
    #[test]
    fn a_command_over_the_system_limit_is_refused_with_advice() {
        let env = environment(&["PATH"]);
        for os in [TargetOs::Linux, TargetOs::MacOs, TargetOs::Windows] {
            let run = |command: &str| {
                let argv = ["bash", "-c", command].map(str::to_owned);
                let (size, limit, _) = command_line_size(&argv, &env, os);
                (size, limit, check_command_line(&argv, &env, os))
            };
            let (one, limit, _) = run("x");
            // Linux counts the command alone, the others everything around it as well.
            let around = if os == TargetOs::Linux { 0 } else { one - 1 };
            let longest = "x".repeat(limit - around);
            assert!(run(&longest).2.is_ok(), "{os:?}");
            let refused = run(&format!("{longest}x"))
                .2
                .expect_err("one over the limit")
                .to_string();
            assert!(
                refused.starts_with(&format!(
                    "Command is too long for this system ({} ",
                    limit + 1
                )),
                "{refused}"
            );
            assert!(refused.contains(&format!("limit {limit}")), "{refused}");
            assert!(refused.ends_with("run that file."), "{refused}");
        }
    }
    #[test]
    fn windows_length_counts_the_escapes_of_quotes() {
        let argv = ["bash".to_owned(), "\"".repeat(20_000)];
        assert!(check_command_line(&argv, &BTreeMap::new(), TargetOs::Windows).is_err());
        assert!(check_command_line(&argv, &BTreeMap::new(), TargetOs::Linux).is_ok());
    }
    #[test]
    fn exit_priority() {
        assert_eq!(describe_exit(None), None);
        assert_eq!(
            describe_exit(Some(&PtyExit {
                exit_code: Some(0),
                cancelled: true,
                timed_out: true
            })),
            Some("timed_out".to_owned())
        );
        assert_eq!(
            describe_exit(Some(&PtyExit {
                exit_code: Some(9),
                cancelled: false,
                timed_out: false
            })),
            Some("exited_9".to_owned())
        );
    }
}
