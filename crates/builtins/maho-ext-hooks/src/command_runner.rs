use crate::output_bounds::*;
use crate::plugin_loader::select_hook_command_for_platform;
use crate::safety::{build_hook_environment, resolve_hook_timeout_seconds};
use crate::types::{ExecutableHookHandler, SupportedHookEvent};
use maho_tools::definition::AbortSignal;
use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

/// How long a pipe may stay silent after the hook ended before a process that still holds it open is
/// no longer waited for.
const EXIT_OUTPUT_GRACE: Duration = Duration::from_millis(250);

pub struct CommandHookRunOptions<'a> {
    pub cwd: &'a Path,
    pub env_passthrough: &'a [String],
    pub output_policy: Option<&'a HookOutputPolicy>,
    pub signal: Option<&'a AbortSignal>,
    pub source_env: Option<&'a BTreeMap<String, String>>,
}
pub struct CommandHookRunResult {
    pub command: String,
    pub cwd: String,
    pub stdout: String,
    pub stderr: String,
    pub exit_code: Option<i32>,
    pub signal: Option<String>,
    pub timed_out: bool,
    pub aborted: bool,
    pub duration_ms: f64,
    pub output_safety: HookOutputSafetyMetadata,
    pub timeout_seconds: f64,
    /// A plain `command` ran in cmd.exe because this Windows machine has no usable bash.
    pub without_bash: bool,
}

pub async fn run_command_hook(
    handler: &ExecutableHookHandler,
    input: &serde_json::Value,
    options: CommandHookRunOptions<'_>,
) -> std::io::Result<CommandHookRunResult> {
    let platform = if cfg!(windows) { "win32" } else { "linux" };
    let command = select_hook_command_for_platform(handler, platform);
    let start = Instant::now();
    let timeout_seconds = resolve_hook_timeout_seconds(handler).map_err(std::io::Error::other)?;
    if options.signal.is_some_and(AbortSignal::is_aborted) {
        return build_result(
            command,
            &options,
            start,
            None,
            None,
            false,
            true,
            timeout_seconds,
            Captured::default(),
            Captured::default(),
        );
    }
    let event: SupportedHookEvent = serde_json::from_value(
        input
            .get("event")
            .cloned()
            .unwrap_or(serde_json::Value::Null),
    )
    .map_err(std::io::Error::other)?;
    let inherited = maho_support::utf8_env()
        .into_iter()
        .collect::<BTreeMap<_, _>>();
    let env = build_hook_environment(
        handler,
        event,
        options.source_env.unwrap_or(&inherited),
        options.env_passthrough,
    );
    // An environment the caller gives is complete.
    let non_utf8_env = if options.source_env.is_none() {
        crate::safety::non_utf8_hook_environment(options.env_passthrough)
    } else {
        Vec::new()
    };
    let (mut process, without_bash) =
        shell_process(command, handler.config.command_windows.is_some());
    process
        .current_dir(options.cwd)
        .env_clear()
        .envs(non_utf8_env)
        .envs(env)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    process.process_group(0);
    // CREATE_NEW_PROCESS_GROUP (0x200) is needed for group kill; CREATE_NO_WINDOW (0x0800_0000) stops
    // a console window from flashing on screen for every hook run, since hook output is captured.
    #[cfg(windows)]
    process.creation_flags(0x0000_0200 | 0x0800_0000);
    let mut child = process.spawn()?;
    let tracked_pid = child.id().and_then(|pid| i32::try_from(pid).ok());
    if let Some(pid) = tracked_pid {
        maho_tools::shell::track_detached_child_pid(pid);
    }
    let result =
        run_spawned_hook(command, input, &options, start, timeout_seconds, &mut child).await;
    if let Some(pid) = tracked_pid {
        maho_tools::shell::untrack_detached_child_pid(pid);
    }
    result.map(|result| CommandHookRunResult {
        without_bash,
        ..result
    })
}

/// The process for a hook command, and whether it is a plain `command` that found no usable bash.
///
/// DIVERGENCE(hooks/command-runner.ts): upstream runs every command in cmd.exe on Windows. Here only
/// `commandWindows` does; a plain `command` is POSIX text for most hooks, so it runs in bash when
/// there is one and in cmd.exe otherwise.
#[cfg(windows)]
fn shell_process(command: &str, is_windows_command: bool) -> (tokio::process::Command, bool) {
    use maho_tools::shell::{find_system_windows_bash, get_shell_config};
    if !is_windows_command
        && let Some(bash) = bash_for_hook(get_shell_config(None), || {
            find_system_windows_bash().found.map(|(bash, _)| bash)
        })
    {
        let mut process = tokio::process::Command::new(bash.shell);
        process.args(bash.args).arg(command);
        return (process, false);
    }
    let cmd = std::env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into());
    let mut process = tokio::process::Command::new(cmd);
    // cmd.exe does not understand the `\"` escaping of `arg`, so the text is passed as written.
    process.raw_arg(format!("/d /s /c \"{command}\""));
    (process, !is_windows_command)
}

#[cfg(not(windows))]
fn shell_process(command: &str, _is_windows_command: bool) -> (tokio::process::Command, bool) {
    let mut process = tokio::process::Command::new("/bin/sh");
    process.args(["-c", command]);
    (process, false)
}

/// The bash a plain `command` runs in on Windows: the default shell, else an installed Git Bash.
///
/// The default shell can be one the user configured, so it can be missing, WSL or no POSIX shell. WSL
/// bash is never used: it takes its script from standard input, where a hook gets its JSON, so the
/// command would not run and a blocking hook would pass.
#[cfg(any(windows, test))]
fn bash_for_hook(
    default_shell: Result<maho_tools::shell::ShellConfig, String>,
    installed_bash: impl FnOnce() -> Option<String>,
) -> Option<maho_tools::shell::ShellConfig> {
    use maho_tools::shell::{ShellConfig, ShellKind, is_wsl_launcher, shell_config_for_path};
    let is_usable = |config: &ShellConfig| {
        matches!(config.kind, Some(ShellKind::Bash | ShellKind::Sh))
            && !is_wsl_launcher(&config.shell)
    };
    default_shell.ok().filter(is_usable).or_else(|| {
        installed_bash()
            .map(|path| shell_config_for_path(&path))
            .filter(is_usable)
    })
}

async fn run_spawned_hook(
    command: &str,
    input: &serde_json::Value,
    options: &CommandHookRunOptions<'_>,
    start: Instant,
    timeout_seconds: f64,
    child: &mut tokio::process::Child,
) -> std::io::Result<CommandHookRunResult> {
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("hook stdout unavailable"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| std::io::Error::other("hook stderr unavailable"))?;
    let stdout_limit = options
        .output_policy
        .and_then(|p| p.max_stdout_bytes)
        .unwrap_or(DEFAULT_STDOUT_LIMIT_BYTES);
    let stderr_limit = options
        .output_policy
        .and_then(|p| p.max_stderr_bytes)
        .unwrap_or(DEFAULT_STDERR_LIMIT_BYTES);
    let mut stdout = StreamCapture::new(stdout, stdout_limit);
    let mut stderr = StreamCapture::new(stderr, stderr_limit);
    let payload = serde_json::to_vec(input).map_err(std::io::Error::other)?;
    let mut stdin = child.stdin.take();
    let write = async move {
        if let Some(stdin) = stdin.as_mut() {
            stdin.write_all(&payload).await?;
            stdin.shutdown().await?;
        }
        Ok::<(), std::io::Error>(())
    };
    tokio::pin!(write);
    let mut written = false;
    let timeout = tokio::time::sleep(
        Duration::try_from_secs_f64(timeout_seconds).map_err(std::io::Error::other)?,
    );
    tokio::pin!(timeout);
    let cancel = async {
        match options.signal {
            Some(signal) => signal.cancelled().await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(cancel);
    let (status, timed_out, mut aborted) = loop {
        tokio::select! {
            result = &mut write, if !written => {
                written = true;
                if let Err(error) = result
                    && error.kind() != std::io::ErrorKind::BrokenPipe
                {
                    kill_child_tree(child).await?;
                    return Err(error);
                }
            }
            result = stdout.read_chunk() => result?,
            result = stderr.read_chunk() => result?,
            status = child.wait() => break (status?, false, false),
            () = &mut timeout => {
                kill_child_tree(child).await?;
                break (child.wait().await?, true, false);
            }
            () = &mut cancel => {
                kill_child_tree(child).await?;
                break (child.wait().await?, false, true);
            }
        }
    };
    // A process the hook left behind can hold the pipes open for as long as it lives.
    if timed_out || aborted {
        // The tree is dead, so only a process that left it can still write: do not follow it.
        let rest = async {
            while stdout.is_open() || stderr.is_open() {
                tokio::select! {
                    result = stdout.read_chunk() => result?,
                    result = stderr.read_chunk() => result?,
                }
            }
            Ok::<(), std::io::Error>(())
        };
        if let Ok(result) = tokio::time::timeout(EXIT_OUTPUT_GRACE, rest).await {
            result?;
        }
    } else {
        // The hook ended by itself, so its exit code stands even when the timeout ends this wait.
        while stdout.is_open() || stderr.is_open() {
            tokio::select! {
                result = stdout.read_chunk() => result?,
                result = stderr.read_chunk() => result?,
                () = tokio::time::sleep(EXIT_OUTPUT_GRACE) => break,
                () = &mut timeout => break,
                () = &mut cancel => {
                    aborted = true;
                    break;
                }
            }
        }
    }
    #[cfg(unix)]
    let signal = {
        use std::os::unix::process::ExitStatusExt;
        status.signal().map(|signal| {
            nix::sys::signal::Signal::try_from(signal).map_or_else(
                |_| format!("SIG{signal}"),
                |signal| signal.as_str().to_owned(),
            )
        })
    };
    #[cfg(not(unix))]
    let signal = None;
    build_result(
        command,
        options,
        start,
        if timed_out || aborted {
            None
        } else {
            status.code()
        },
        signal,
        timed_out,
        aborted,
        timeout_seconds,
        stdout.finish(),
        stderr.finish(),
    )
}

/// End the hook and its descendants, and reap the hook.
async fn kill_child_tree(child: &mut tokio::process::Child) -> std::io::Result<()> {
    // The id is there only until the child is reaped, so it cannot name another process.
    if let Some(pid) = child.id().and_then(|pid| i32::try_from(pid).ok()) {
        tokio::task::spawn_blocking(move || maho_tools::shell::kill_process_tree(pid))
            .await
            .map_err(std::io::Error::other)?;
    }
    child.kill().await
}

#[derive(Default)]
struct Captured {
    text: String,
    total_bytes: usize,
    kept_bytes: usize,
}

/// Keeps the first `limit` bytes of a stream and counts the rest.
struct StreamCapture<R> {
    /// `None` once the stream ended.
    stream: Option<R>,
    limit: usize,
    kept: Vec<u8>,
    total_bytes: usize,
    buffer: Vec<u8>,
}
impl<R: AsyncRead + Unpin> StreamCapture<R> {
    fn new(stream: R, limit: usize) -> Self {
        Self {
            stream: Some(stream),
            limit,
            kept: Vec::new(),
            total_bytes: 0,
            buffer: vec![0; 8192],
        }
    }
    fn is_open(&self) -> bool {
        self.stream.is_some()
    }
    /// Take what the stream has next. Never returns after its end; dropping the future loses nothing.
    async fn read_chunk(&mut self) -> std::io::Result<()> {
        let Some(stream) = &mut self.stream else {
            return std::future::pending().await;
        };
        let bytes = stream.read(&mut self.buffer).await?;
        if bytes == 0 {
            self.stream = None;
        }
        self.total_bytes += bytes;
        let keep = bytes.min(self.limit.saturating_sub(self.kept.len()));
        self.kept.extend_from_slice(&self.buffer[..keep]);
        Ok(())
    }
    /// Decoded once here, so a character split between two reads stays whole.
    fn finish(self) -> Captured {
        Captured {
            text: String::from_utf8_lossy(&self.kept).into_owned(),
            total_bytes: self.total_bytes,
            kept_bytes: self.kept.len(),
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "mirrors upstream result builder's complete exit and capture record"
)]
fn build_result(
    command: &str,
    options: &CommandHookRunOptions<'_>,
    start: Instant,
    exit_code: Option<i32>,
    signal: Option<String>,
    timed_out: bool,
    aborted: bool,
    timeout_seconds: f64,
    stdout: Captured,
    stderr: Captured,
) -> std::io::Result<CommandHookRunResult> {
    let stdout = apply_hook_output_safety(
        HookStream::Stdout,
        &stdout.text,
        options.output_policy,
        Some(CaptureMetadata {
            original_bytes: stdout.total_bytes,
            truncated: stdout.total_bytes > stdout.kept_bytes,
        }),
    )?;
    let stderr = apply_hook_output_safety(
        HookStream::Stderr,
        &stderr.text,
        options.output_policy,
        Some(CaptureMetadata {
            original_bytes: stderr.total_bytes,
            truncated: stderr.total_bytes > stderr.kept_bytes,
        }),
    )?;
    Ok(CommandHookRunResult {
        command: command.to_owned(),
        cwd: options.cwd.to_string_lossy().into_owned(),
        stdout: stdout.text,
        stderr: stderr.text,
        exit_code,
        signal,
        timed_out,
        aborted,
        duration_ms: start.elapsed().as_secs_f64() * 1000.0,
        output_safety: HookOutputSafetyMetadata {
            stdout: stdout.safety,
            stderr: stderr.safety,
        },
        timeout_seconds,
        without_bash: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::parse_hook_config;
    use crate::types::{HookDiscoveryTiming, HookSourceMetadata, HookSourceScope};
    use serde_json::json;
    fn handler(command: &str) -> ExecutableHookHandler {
        parse_hook_config(
            &json!({"hooks":{"PreToolUse":[{"hooks":[{"type":"command","command":command}]}]}}),
            &HookSourceMetadata {
                scope: HookSourceScope::Project,
                source_path: "/repo/hooks.json".to_owned(),
                display_order: 1,
                discovered_at: HookDiscoveryTiming::PreSession,
                plugin_root: None,
                manifest_path: None,
                plugin_env: None,
            },
        )
        .executable_handlers
        .remove(0)
    }
    fn options(path: &Path) -> CommandHookRunOptions<'_> {
        CommandHookRunOptions {
            cwd: path,
            env_passthrough: &[],
            output_policy: None,
            signal: None,
            source_env: None,
        }
    }
    #[tokio::test]
    async fn stdin_stdout_stderr_exit_metadata() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let result = run_command_hook(
            &handler("cat; printf stderr-marker >&2; exit 7"),
            &json!({"event":"PreToolUse","toolName":"Bash"}),
            options(dir.path()),
        )
        .await?;
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&result.stdout)
                .map_err(std::io::Error::other)?,
            json!({"event":"PreToolUse","toolName":"Bash"})
        );
        assert_eq!(result.stderr, "stderr-marker");
        assert_eq!(result.exit_code, Some(7));
        assert!(!result.aborted && !result.timed_out);
        Ok(())
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn a_value_that_is_not_utf8_reaches_a_hook_only_by_an_allowed_name() -> std::io::Result<()>
    {
        use maho_support::test_env::{has_not_utf8_variables, report_command};
        if !has_not_utf8_variables(concat!(
            module_path!(),
            "::a_value_that_is_not_utf8_reaches_a_hook_only_by_an_allowed_name"
        )) {
            return Ok(());
        }
        let dir = tempfile::tempdir()?;
        let hook = handler(&report_command("DATA", "DB_PASSWORD"));
        let event = json!({"event":"PreToolUse"});
        let allowed = ["DATA".to_owned()];
        let given = BTreeMap::new();
        for (env_passthrough, source_env, expected) in [
            (&[][..], None, "none|none"),
            (&allowed[..], None, "data|none"),
            (&allowed[..], Some(&given), "none|none"),
        ] {
            let options = CommandHookRunOptions {
                env_passthrough,
                source_env,
                ..options(dir.path())
            };
            let result = run_command_hook(&hook, &event, options).await?;
            assert_eq!(result.stdout, expected);
        }
        Ok(())
    }
    #[tokio::test]
    async fn invalid_timeout_prevents_spawn() {
        let mut hook = handler("exit 0");
        hook.config.timeout = Some(0.0);
        assert!(
            run_command_hook(
                &hook,
                &json!({"event":"SessionStart"}),
                options(Path::new("/tmp"))
            )
            .await
            .is_err()
        );
    }
    #[tokio::test]
    async fn timeout_kills_process_group() -> std::io::Result<()> {
        let mut hook = handler("while :; do :; done");
        hook.config.timeout = Some(0.02);
        let dir = tempfile::tempdir()?;
        let result =
            run_command_hook(&hook, &json!({"event":"SessionStart"}), options(dir.path())).await?;
        assert!(result.timed_out);
        assert_eq!(result.exit_code, None);
        Ok(())
    }
    #[tokio::test]
    async fn timeout_interrupts_a_child_that_never_reads_large_stdin() -> std::io::Result<()> {
        let mut hook = handler("while :; do :; done");
        hook.config.timeout = Some(0.02);
        let dir = tempfile::tempdir()?;
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            run_command_hook(
                &hook,
                &json!({"event":"UserPromptSubmit","prompt":"x".repeat(1_000_000)}),
                options(dir.path()),
            ),
        )
        .await
        .map_err(std::io::Error::other)??;
        assert!(result.timed_out);
        assert_eq!(result.exit_code, None);
        Ok(())
    }
    #[tokio::test]
    async fn already_aborted_never_spawns() -> std::io::Result<()> {
        let signal = AbortSignal::default();
        signal.abort();
        let mut opts = options(Path::new("/tmp"));
        opts.signal = Some(&signal);
        let result =
            run_command_hook(&handler("exit 9"), &json!({"event":"SessionStart"}), opts).await?;
        assert!(result.aborted);
        assert_eq!(result.exit_code, None);
        Ok(())
    }
    async fn capture(stream: impl AsyncRead + Unpin, limit: usize) -> std::io::Result<Captured> {
        let mut capture = StreamCapture::new(stream, limit);
        while capture.is_open() {
            capture.read_chunk().await?;
        }
        Ok(capture.finish())
    }
    #[tokio::test]
    async fn capture_caps_before_concatenation() -> std::io::Result<()> {
        let captured = capture(&vec![b'x'; 4096][..], 128).await?;
        assert_eq!(captured.total_bytes, 4096);
        assert_eq!(captured.kept_bytes, 128);
        assert_eq!(captured.text.len(), 128);
        Ok(())
    }
    #[tokio::test]
    async fn capture_keeps_a_character_split_between_reads() -> std::io::Result<()> {
        let (first, second) = "가".as_bytes().split_at(1);
        assert_eq!(capture(first.chain(second), 128).await?.text, "가");
        Ok(())
    }
    const GIT_BASH: &str = r"C:\Program Files\Git\bin\bash.exe";
    /// Default shells a hook must not run in, and the error for a configured shell that is missing.
    fn unusable_default_shells() -> Vec<Result<maho_tools::shell::ShellConfig, String>> {
        let mut shells: Vec<_> = [
            r"C:\Windows\System32\bash.exe",
            r"C:\Windows\Sysnative\bash.exe",
            r"C:\Users\me\AppData\Local\Microsoft\WindowsApps\bash.exe",
            r"C:\Windows\System32\cmd.exe",
        ]
        .map(|path| Ok(maho_tools::shell::shell_config_for_path(path)))
        .into();
        shells.push(Err(
            r"SENPI_GIT_BASH_PATH points to a missing shell: D:\gone\bash.exe".to_owned(),
        ));
        shells
    }
    #[test]
    fn hooks_use_installed_git_bash_when_the_configured_shell_is_unusable() {
        for shell in unusable_default_shells() {
            let label = format!("{shell:?}");
            let bash = bash_for_hook(shell, || Some(GIT_BASH.to_owned())).expect("Git Bash");
            assert_eq!(bash.shell, GIT_BASH, "{label}");
            assert_eq!(bash.args, ["-c"], "{label}");
            assert_eq!(bash.command_transport, None, "{label}");
        }
    }
    #[test]
    fn hooks_never_run_in_wsl_bash() {
        for shell in unusable_default_shells() {
            let label = format!("{shell:?}");
            assert_eq!(bash_for_hook(shell, || None), None, "{label}");
        }
        let wsl = r"C:\Windows\System32\bash.exe";
        assert_eq!(
            bash_for_hook(Err("none".to_owned()), || Some(wsl.to_owned())),
            None
        );
    }
    #[test]
    fn hooks_use_a_usable_default_shell_without_another_lookup() {
        let msys = maho_tools::shell::shell_config_for_path(r"D:\msys64\usr\bin\bash.exe");
        let chosen = bash_for_hook(Ok(msys.clone()), || panic!("looked for another bash"));
        assert_eq!(chosen, Some(msys));
    }
    /// Runs `timeout_kills_process_group` again in a process with a variable that is not Unicode, so
    /// reading the environment for the hook and for ending it must not panic.
    #[test]
    fn a_variable_that_is_not_unicode_does_not_break_a_hook_or_its_timeout() {
        #[cfg(unix)]
        let value: std::ffi::OsString = std::os::unix::ffi::OsStringExt::from_vec(vec![0xff]);
        #[cfg(windows)]
        let value: std::ffi::OsString = std::os::windows::ffi::OsStringExt::from_wide(&[0xd800]);
        let output = std::process::Command::new(std::env::current_exe().expect("test program"))
            .args([
                "--exact",
                "command_runner::tests::timeout_kills_process_group",
            ])
            .env("MHC_TEST_NOT_UNICODE", value)
            .output()
            .expect("run the test program");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{stdout}");
        assert!(stdout.contains("1 passed"), "{stdout}");
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn background_child_that_holds_the_pipes_does_not_hold_the_hook() -> std::io::Result<()> {
        let result = tokio::time::timeout(
            Duration::from_secs(20),
            run_command_hook(
                &handler("sleep 60 & echo $!"),
                &json!({"event":"SessionStart"}),
                options(Path::new("/")),
            ),
        )
        .await
        .map_err(std::io::Error::other)??;
        assert_eq!(result.exit_code, Some(0));
        assert!(!result.timed_out && !result.aborted);
        // It was left running, as a hook that starts a server expects.
        kill_pid(&result.stdout);
        Ok(())
    }
    /// End a process that must still be alive.
    #[cfg(unix)]
    fn kill_pid(pid: &str) {
        let pid = pid.trim().parse().expect("pid");
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid),
            nix::sys::signal::Signal::SIGKILL,
        )
        .expect("process is alive");
    }
    /// A named pipe whose lines, and then `None` when no process holds its write end, are received.
    #[cfg(unix)]
    fn hook_pipe(dir: &Path) -> (String, std::sync::mpsc::Receiver<Option<String>>) {
        use std::io::BufRead;
        let path = dir.join("pipe");
        let made = std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .expect("mkfifo");
        assert!(made.success());
        let name = path.to_string_lossy().into_owned();
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let file = std::fs::File::open(path).expect("open the pipe");
            for line in std::io::BufReader::new(file).lines() {
                if sender.send(Some(line.expect("line"))).is_err() {
                    return;
                }
            }
            // The test may have failed already and dropped its end.
            let _ = sender.send(None);
        });
        (name, receiver)
    }
    /// Run a hook that writes one line to its pipe, and let its timeout pass only after that line.
    ///
    /// The clock is paused, and it moves to the next timer only while no blocking task runs, so the
    /// blocking receive holds the timeout back until the hook is ready.
    #[cfg(unix)]
    async fn time_out_when_ready(
        script: impl FnOnce(&str) -> String,
    ) -> std::io::Result<(
        CommandHookRunResult,
        String,
        std::sync::mpsc::Receiver<Option<String>>,
    )> {
        let dir = tempfile::tempdir()?;
        let (pipe, lines) = hook_pipe(dir.path());
        let ready = tokio::task::spawn_blocking(move || {
            let line = lines
                .recv_timeout(Duration::from_secs(20))
                .expect("the hook gets ready")
                .expect("a line before the end");
            (line, lines)
        });
        let mut hook = handler(&script(&pipe));
        hook.config.timeout = Some(1.0);
        // No outer time limit: on this clock it would pass while the killed hook is being reaped.
        let result =
            run_command_hook(&hook, &json!({"event":"SessionStart"}), options(dir.path())).await?;
        let (line, lines) = ready.await.map_err(std::io::Error::other)?;
        Ok((result, line, lines))
    }
    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn timeout_ends_the_children_of_the_hook() -> std::io::Result<()> {
        let (result, line, lines) =
            time_out_when_ready(|pipe| format!("exec 3>'{pipe}'; sleep 60 & echo ready >&3; wait"))
                .await?;
        assert_eq!(line, "ready");
        assert!(result.timed_out);
        assert_eq!(result.exit_code, None);
        // The background child inherited the write end: the pipe ends when that child is gone.
        assert_eq!(lines.recv_timeout(Duration::from_secs(20)), Ok(None));
        Ok(())
    }
    /// Linux only for the `setsid` program; the code under test is the same on macOS.
    #[cfg(target_os = "linux")]
    #[tokio::test(start_paused = true)]
    async fn timeout_does_not_wait_for_a_child_in_its_own_session() -> std::io::Result<()> {
        let (result, pid, _lines) = time_out_when_ready(|pipe| {
            format!("exec 3>'{pipe}'; setsid sh -c 'echo $$ >&3; exec sleep 60 3>&-' & wait")
        })
        .await?;
        assert!(result.timed_out);
        kill_pid(&pid);
        Ok(())
    }
    #[cfg(windows)]
    async fn run_windows(command: &str, windows: Option<&str>) -> std::io::Result<String> {
        let dir = tempfile::tempdir()?;
        std::fs::create_dir(dir.path().join("with space"))?;
        std::fs::write(
            dir.path().join(r"with space\check.cmd"),
            "@echo checked %~1\r\n",
        )?;
        let mut hook = handler(command);
        hook.config.command_windows = windows.map(str::to_owned);
        hook.source.plugin_env = Some(BTreeMap::from([(
            "PLUGIN_ROOT".to_owned(),
            dir.path().to_string_lossy().into_owned(),
        )]));
        let result =
            run_command_hook(&hook, &json!({"event":"SessionStart"}), options(dir.path())).await?;
        assert_eq!(result.exit_code, Some(2), "{}", result.stderr);
        Ok(result
            .stdout
            .trim()
            .replace(&*dir.path().to_string_lossy(), "<root>"))
    }
    #[cfg(windows)]
    #[tokio::test]
    async fn command_windows_runs_in_cmd() -> std::io::Result<()> {
        assert_eq!(
            run_windows("exit 1", Some("echo %PLUGIN_ROOT%& exit 2")).await?,
            "<root>"
        );
        assert_eq!(
            run_windows(
                "exit 1",
                Some(r#"call "%PLUGIN_ROOT%\with space\check.cmd" "a b"& exit 2"#)
            )
            .await?,
            "checked a b"
        );
        Ok(())
    }
    #[cfg(windows)]
    #[tokio::test]
    async fn plain_command_runs_in_git_bash() -> std::io::Result<()> {
        assert_eq!(
            run_windows("printf '%s' \"$PLUGIN_ROOT\"; exit 2", None).await?,
            "<root>"
        );
        Ok(())
    }
    #[cfg(windows)]
    #[tokio::test]
    async fn background_child_that_holds_the_pipe_does_not_hold_the_hook() -> std::io::Result<()> {
        let mut hook = handler("exit 1");
        hook.config.command_windows =
            Some("echo started& start /b ping -n 40 127.0.0.1 2>nul".to_owned());
        let result = tokio::time::timeout(
            Duration::from_secs(20),
            run_command_hook(
                &hook,
                &json!({"event":"SessionStart"}),
                options(&std::env::temp_dir()),
            ),
        )
        .await
        .map_err(std::io::Error::other)??;
        assert!(result.stdout.starts_with("started"));
        assert!(!result.timed_out && !result.aborted);
        Ok(())
    }
    #[test]
    fn windows_command_selection() {
        let mut hook = handler("posix");
        hook.config.command_windows = Some("windows".to_owned());
        assert_eq!(select_hook_command_for_platform(&hook, "win32"), "windows");
        assert_eq!(select_hook_command_for_platform(&hook, "darwin"), "posix");
    }
}
