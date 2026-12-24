//! How a child runs. [`TaskRunner`] is the interface; [`ProcessRunner`] runs the child as a
//! non-interactive `mhc -p` process of the current executable, with its own session (so a later run
//! of the same task resumes it), its final answer on stdout redirected to the task's output file
//! and stderr to its log. Behavior spec: `docs/cleanroom/specs/task.md` §3.
use crate::settings::{DEPTH_ENV, PARENT_SESSION_ENV, ROOT_SESSION_ENV, TASK_ID_ENV};
use maho_config::allowed_providers::ALLOWED_PROVIDERS_SETTING;
use maho_ext_api::ChildPermissions;
use std::ffi::{OsStr, OsString};
use std::future::Future;
use std::io::{Seek, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The longest command line one launch may have, not counting the terminating NUL that both
/// limits include. Windows takes 32,767 UTF-16 units for the whole line (`CreateProcessW`); Linux
/// takes 128 KiB for any one argument (`MAX_ARG_STRLEN`) and far more for all of them. The other
/// systems are held to the Linux bound.
const MAX_COMMAND_LINE: usize = if cfg!(windows) {
    32_767 - 1
} else {
    128 * 1024 - 1
};

/// Cancellation shared between a run and whoever may stop it.
#[derive(Clone, Debug)]
pub struct CancelToken(tokio::sync::watch::Sender<bool>);

impl Default for CancelToken {
    fn default() -> Self {
        Self(tokio::sync::watch::channel(false).0)
    }
}

impl CancelToken {
    pub fn cancel(&self) {
        self.0.send_replace(true);
    }
    pub fn is_cancelled(&self) -> bool {
        *self.0.borrow()
    }
    /// Resolves once cancelled (immediately when already cancelled).
    pub async fn cancelled(&self) {
        let mut receiver = self.0.subscribe();
        let _ = receiver.wait_for(|cancelled| *cancelled).await;
    }
}

/// Everything one run needs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunSpec {
    pub task_id: String,
    pub session_id: String,
    pub cwd: PathBuf,
    /// The user message of this run (the task, or the follow-up of a resume).
    pub prompt: String,
    /// File whose contents are appended to the child's system prompt.
    pub system_prompt_file: Option<PathBuf>,
    pub model: Option<String>,
    pub thinking: Option<String>,
    /// The `provider/id` models the child is scoped to under `task.allowedProviders` (never
    /// empty; see [`crate::child_model_scope::child_model_scope`]), passed as `--models`. A
    /// command line too long for the system, which the scope is part of, refuses the run.
    pub scoped_models: Option<Vec<String>>,
    /// Tool allowlist (`None` = the child's defaults).
    pub tools: Option<Vec<String>>,
    pub exclude_tools: Vec<String>,
    /// Depth of the child (parent depth + 1).
    pub depth: u32,
    pub output_path: PathBuf,
    pub log_path: PathBuf,
    pub sessions_dir: PathBuf,
    /// Root session of the chain that started this run (passed to the child as
    /// `MHC_TASK_ROOT_SESSION`).
    pub root_session: Option<String>,
    /// Session that spawned the task (passed to the child as `MAHO_TASK_PARENT_SESSION`).
    pub parent_session: Option<String>,
    /// The spawning session's permission mode, read when the run starts. Its `--exclude-tools`
    /// entries are added to the child's own exclusions.
    pub permissions: ChildPermissions,
}

impl RunSpec {
    /// The variables added to the child's inherited environment (task.md §3 and Delta D1): depth,
    /// task id, root session (the parent when the record has no root) and parent session.
    pub fn child_env(&self) -> Vec<(&'static str, String)> {
        let parent = self.parent_session.clone().unwrap_or_default();
        let root = self
            .root_session
            .clone()
            .filter(|root| !root.trim().is_empty())
            .unwrap_or_else(|| parent.clone());
        vec![
            (DEPTH_ENV, self.depth.to_string()),
            (TASK_ID_ENV, self.task_id.clone()),
            (ROOT_SESSION_ENV, root),
            (PARENT_SESSION_ENV, parent),
        ]
    }
}

/// How a run ended.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunOutcome {
    pub exit_code: Option<i32>,
    pub cancelled: bool,
    /// The child could not be started (or waited on).
    pub error: Option<String>,
}

impl RunOutcome {
    pub fn succeeded(&self) -> bool {
        !self.cancelled && self.error.is_none() && self.exit_code == Some(0)
    }
}

/// Runs children. `on_start` receives the child's pid once it is running.
pub trait TaskRunner: Send + Sync {
    fn run<'a>(
        &'a self,
        spec: &'a RunSpec,
        cancel: CancelToken,
        on_start: Box<dyn FnOnce(Option<u32>) + Send + 'a>,
    ) -> BoxFuture<'a, RunOutcome>;
}

/// Runs each child as `<exe> -p ...`.
#[derive(Clone, Debug)]
pub struct ProcessRunner {
    pub exe: PathBuf,
    /// Arguments placed before the generated ones (tests, wrappers).
    pub leading_args: Vec<OsString>,
}

impl ProcessRunner {
    pub fn new(exe: impl Into<PathBuf>) -> Self {
        Self {
            exe: exe.into(),
            leading_args: Vec::new(),
        }
    }

    /// The current executable.
    ///
    /// # Errors
    /// When the executable path cannot be determined.
    pub fn current_exe() -> std::io::Result<Self> {
        std::env::current_exe().map(Self::new)
    }

    /// How much of [`MAX_COMMAND_LINE`] a launch with `args` uses: what is measured, its size and
    /// the unit.
    fn command_line_use(&self, args: &[OsString]) -> (&'static str, usize, &'static str) {
        let line = self.leading_args.iter().chain(args);
        if cfg!(windows) {
            (
                "command line",
                windows_command_line_units(&self.exe, line),
                "UTF-16 units",
            )
        } else {
            (
                "longest command-line argument",
                line.map(|arg| arg.len()).max().unwrap_or_default(),
                "bytes",
            )
        }
    }

    /// Refuses a run of a scoped child whose command line is longer than this system takes. The
    /// scope is part of the line and an unscoped child would use every model, so nothing is cut or
    /// dropped to make it fit.
    fn check_command_line(&self, spec: &RunSpec, args: &[OsString]) -> Result<(), String> {
        let Some(scope) = &spec.scoped_models else {
            return Ok(());
        };
        let (what, used, unit) = self.command_line_use(args);
        if used <= MAX_COMMAND_LINE {
            return Ok(());
        }
        Err(format!(
            "The {what} of this child is {used} {unit}, over the {MAX_COMMAND_LINE} this system allows, so the child was not started. Its model scope ({} models under {ALLOWED_PROVIDERS_SETTING}) is part of the command line and is neither cut nor dropped, because an unscoped child would use every model.",
            scope.len()
        ))
    }

    /// The child's command-line arguments (after `leading_args`); the last two are `--` and the
    /// prompt, which a run replaces with `-` (stdin) when the line would be too long.
    pub fn args(spec: &RunSpec) -> Vec<OsString> {
        let mut args: Vec<OsString> = vec![
            "-p".into(),
            "--mode".into(),
            "text".into(),
            "--session-dir".into(),
            spec.sessions_dir.clone().into_os_string(),
            "--session-id".into(),
            spec.session_id.clone().into(),
            "--name".into(),
            spec.task_id.clone().into(),
        ];
        if let Some(model) = &spec.model {
            args.push("--model".into());
            args.push(model.into());
        }
        if let Some(thinking) = &spec.thinking {
            args.push("--thinking".into());
            args.push(thinking.into());
        }
        if let Some(scope) = &spec.scoped_models {
            args.push("--models".into());
            args.push(scope.join(",").into());
        }
        if let Some(file) = &spec.system_prompt_file {
            args.push("--append-system-prompt".into());
            args.push(file.clone().into_os_string());
        }
        if let Some(tools) = &spec.tools {
            args.push("--tools".into());
            args.push(tools.join(",").into());
        }
        let mut permissions = spec.permissions.clone();
        let mut exclude = spec.exclude_tools.clone();
        for tool in &permissions.exclude_tools {
            if !exclude.contains(tool) {
                exclude.push(tool.clone());
            }
        }
        permissions.exclude_tools = exclude;
        args.extend(permissions.args().into_iter().map(OsString::from));
        args.push("--".into());
        args.push(spec.prompt.clone().into());
        args
    }
}

/// UTF-16 units of the command line Windows gets for `program` and `args`, counted as
/// `std::process::Command` builds it: the program always quoted, each argument after a space.
fn windows_command_line_units(
    program: &Path,
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
) -> usize {
    let program = program.to_string_lossy().encode_utf16().count() + 2;
    args.into_iter().fold(program, |units, arg| {
        units + 1 + windows_argument_units(&arg.as_ref().to_string_lossy())
    })
}

/// UTF-16 units one argument takes on that command line: quoted when empty or holding a space or
/// tab, with a quote escaped and the backslashes before it doubled.
fn windows_argument_units(arg: &str) -> usize {
    let quoted = arg.is_empty() || arg.contains([' ', '\t']);
    let mut units = if quoted { 2 } else { 0 };
    let mut backslashes = 0;
    for c in arg.chars() {
        if c == '\\' {
            backslashes += 1;
        } else {
            if c == '"' {
                // The quote gets a backslash of its own, and the ones before it are doubled.
                units += backslashes + 1;
            }
            backslashes = 0;
        }
        units += c.len_utf16();
    }
    if quoted {
        // Those before the closing quote are doubled too.
        units += backslashes;
    }
    units
}

fn open(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::File::create(path)
}

/// `prompt` in an unnamed temporary file, ready to be read. Unlike a pipe it is complete before the
/// child starts, so a parent that exits cannot cut it short.
fn prompt_file(prompt: &str) -> std::io::Result<std::fs::File> {
    let mut file = tempfile::tempfile()?;
    file.write_all(prompt.as_bytes())?;
    file.rewind()?;
    Ok(file)
}

impl TaskRunner for ProcessRunner {
    fn run<'a>(
        &'a self,
        spec: &'a RunSpec,
        cancel: CancelToken,
        on_start: Box<dyn FnOnce(Option<u32>) + Send + 'a>,
    ) -> BoxFuture<'a, RunOutcome> {
        Box::pin(async move {
            let failed = |error: String| RunOutcome {
                error: Some(error),
                ..RunOutcome::default()
            };
            let mut args = Self::args(spec);
            let long_prompt = self.command_line_use(&args).1 > MAX_COMMAND_LINE;
            if long_prompt {
                // `-` makes the child read its prompt from stdin, which has no size limit.
                args.truncate(args.len() - 2);
                args.push("-".into());
            }
            if let Err(error) = self.check_command_line(spec, &args) {
                return failed(error);
            }
            let (stdout, stderr) = match (open(&spec.output_path), open(&spec.log_path)) {
                (Ok(out), Ok(err)) => (out, err),
                (Err(error), _) | (_, Err(error)) => {
                    return failed(format!("cannot create the task output files: {error}"));
                }
            };
            if let Err(error) = std::fs::create_dir_all(&spec.sessions_dir) {
                return failed(format!("cannot create the task session directory: {error}"));
            }
            let stdin = if long_prompt {
                match prompt_file(&spec.prompt) {
                    Ok(file) => Stdio::from(file),
                    Err(error) => {
                        return failed(format!("cannot hand the prompt to the child: {error}"));
                    }
                }
            } else {
                Stdio::null()
            };
            let mut command = tokio::process::Command::new(&self.exe);
            command
                .args(&self.leading_args)
                .args(&args)
                .current_dir(&spec.cwd)
                .envs(spec.child_env())
                .stdin(stdin)
                .stdout(Stdio::from(stdout))
                .stderr(Stdio::from(stderr))
                // A background child outlives a parent that exits; its output stays on disk.
                .kill_on_drop(false);
            let mut child = match command.spawn() {
                Ok(child) => child,
                Err(error) => {
                    return failed(format!("cannot start {}: {error}", self.exe.display()));
                }
            };
            on_start(child.id());
            tokio::select! {
                status = child.wait() => match status {
                    Ok(status) => RunOutcome { exit_code: status.code(), ..RunOutcome::default() },
                    Err(error) => failed(format!("waiting for the child failed: {error}")),
                },
                () = cancel.cancelled() => {
                    let _ = child.start_kill();
                    let status = child.wait().await.ok();
                    RunOutcome {
                        exit_code: status.and_then(|status| status.code()),
                        cancelled: true,
                        error: None,
                    }
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(dir: &std::path::Path) -> RunSpec {
        RunSpec {
            task_id: "T".into(),
            session_id: "sid".into(),
            cwd: dir.to_path_buf(),
            prompt: "-starts with a dash".into(),
            system_prompt_file: Some(dir.join("p.md")),
            model: Some("a/b".into()),
            thinking: Some("low".into()),
            scoped_models: None,
            tools: Some(vec!["read".into(), "grep".into()]),
            exclude_tools: vec!["bash".into()],
            depth: 1,
            output_path: dir.join("T.md"),
            log_path: dir.join("T.log"),
            sessions_dir: dir.join("sessions"),
            root_session: None,
            parent_session: None,
            permissions: ChildPermissions::default(),
        }
    }

    /// task.md Delta D1 test 5: the child's environment carries the owner session.
    #[test]
    fn child_env_carries_parent_and_root() {
        let dir = std::path::Path::new("/s");
        let mut run = spec(dir);
        run.parent_session = Some("P".into());
        let env = run.child_env();
        let get = |key: &str| env.iter().find(|(k, _)| *k == key).map(|(_, v)| v.clone());
        assert_eq!(get(PARENT_SESSION_ENV).as_deref(), Some("P"));
        assert_eq!(
            get(ROOT_SESSION_ENV).as_deref(),
            Some("P"),
            "root falls back to the parent"
        );
        assert_eq!(get(TASK_ID_ENV).as_deref(), Some("T"));
        assert_eq!(get(DEPTH_ENV).as_deref(), Some("1"));
        run.root_session = Some("R".into());
        let env = run.child_env();
        assert!(env.contains(&(ROOT_SESSION_ENV, "R".to_owned())));
        assert!(env.contains(&(PARENT_SESSION_ENV, "P".to_owned())));
    }

    #[test]
    fn builds_print_mode_arguments() {
        let dir = std::path::Path::new("/s");
        let args: Vec<String> = ProcessRunner::args(&spec(dir))
            .into_iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        // Path arguments are real OS paths, so build them with the platform's separator.
        let sessions = dir.join("sessions").to_string_lossy().into_owned();
        let prompt_file = dir.join("p.md").to_string_lossy().into_owned();
        assert_eq!(
            args,
            [
                "-p",
                "--mode",
                "text",
                "--session-dir",
                &sessions,
                "--session-id",
                "sid",
                "--name",
                "T",
                "--model",
                "a/b",
                "--thinking",
                "low",
                "--append-system-prompt",
                &prompt_file,
                "--tools",
                "read,grep",
                "--exclude-tools",
                "bash",
                "--",
                "-starts with a dash"
            ]
        );
    }

    /// omo #16712: a child under `task.allowedProviders` starts scoped to the listed models.
    #[test]
    fn passes_the_child_model_scope_as_models() {
        let dir = std::path::Path::new("/s");
        let mut run = spec(dir);
        let args = |run: &RunSpec| -> Vec<String> {
            ProcessRunner::args(run)
                .into_iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        };
        assert!(!args(&run).contains(&"--models".to_owned()), "unscoped");
        run.scoped_models = Some(vec!["a/b".into(), "a/c".into()]);
        let args = args(&run);
        let at = args.iter().position(|a| a == "--models").expect("--models");
        assert_eq!(args[at + 1], "a/b,a/c");
        assert!(at < args.iter().position(|a| a == "--").expect("--"));
    }

    /// The scope is part of the command line, which an operating system caps (the whole line on
    /// Windows, each argument elsewhere): a line past the cap refuses the run before anything is
    /// created or spawned instead of starting the child unscoped, and a scope that takes much of
    /// the cap still goes on while the line fits.
    #[tokio::test]
    async fn refuses_a_command_line_too_long_for_the_system() {
        let dir = tempfile::tempdir().expect("tmp");
        // The executable is missing, so only a refusal made before the spawn can name the scope.
        let runner = ProcessRunner::new(dir.path().join("missing"));
        let mut run = spec(dir.path());
        run.scoped_models = Some(vec!["m".repeat(MAX_COMMAND_LINE + 1)]);
        let outcome = runner
            .run(&run, CancelToken::default(), Box::new(|_| {}))
            .await;
        let error = outcome.error.expect("refused");
        assert!(error.contains(ALLOWED_PROVIDERS_SETTING), "{error}");
        assert!(!error.contains("cannot start"), "{error}");
        assert!(
            !run.output_path.exists(),
            "no output file for a refused run"
        );
        run.scoped_models = Some(vec!["m".repeat(MAX_COMMAND_LINE / 2 + 1_000)]);
        let outcome = runner
            .run(&run, CancelToken::default(), Box::new(|_| {}))
            .await;
        assert!(
            outcome
                .error
                .is_some_and(|error| error.contains("cannot start")),
            "a scope past half the cap goes on to the spawn"
        );
    }

    /// Issue #35: a prompt the command line cannot hold reaches the child whole, through stdin.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_prompt_too_long_for_the_command_line_goes_through_stdin() {
        let dir = tempfile::tempdir().expect("tmp");
        let mut runner = ProcessRunner::new("/bin/sh");
        runner.leading_args = ["-c", "for last; do :; done; echo \"$last\"; cat", "sh"]
            .map(OsString::from)
            .to_vec();
        let mut run = spec(dir.path());
        for (len, by_stdin) in [
            (MAX_COMMAND_LINE, false),
            (MAX_COMMAND_LINE + 1, true),
            (3 * MAX_COMMAND_LINE, true),
        ] {
            run.prompt = "p".repeat(len);
            let outcome = runner
                .run(&run, CancelToken::default(), Box::new(|_| {}))
                .await;
            assert!(outcome.succeeded(), "{len}: {outcome:?}");
            let output = std::fs::read_to_string(&run.output_path).expect("output");
            let expected = if by_stdin {
                format!("-\n{}", run.prompt)
            } else {
                format!("{}\n", run.prompt)
            };
            assert!(output == expected, "{len}: got {} bytes", output.len());
        }
    }

    /// The Windows line is counted as `std::process::Command` builds it, so a launch is refused
    /// only when the system would refuse it.
    #[test]
    fn counts_the_windows_command_line_as_std_builds_it() {
        let units = |args: &[&str]| windows_command_line_units(Path::new("mhc"), args);
        // The program is always quoted and each argument follows a space.
        assert_eq!(units(&[]), 5); // "mhc"
        assert_eq!(units(&["-p", "x"]), 10); // "mhc" -p x
        // Empty arguments and ones with a space are quoted.
        assert_eq!(units(&[""]), 8); // "mhc" ""
        assert_eq!(units(&["a b"]), 11); // "mhc" "a b"
        // A quote is escaped, and the backslashes before it are doubled.
        assert_eq!(units(&[r#"a"b"#]), 10); // "mhc" a\"b
        assert_eq!(units(&[r#"a\"b"#]), 12); // "mhc" a\\\"b
        // So are those before the closing quote; elsewhere they stay as they are.
        assert_eq!(units(&[r"a b\"]), 13); // "mhc" "a b\\"
        assert_eq!(units(&[r"a\b"]), 9); // "mhc" a\b
        // A character outside the BMP takes two units.
        assert_eq!(units(&["\u{1F600}"]), 8);
    }

    /// F4: a child gets the parent's preset and rules, so it cannot run with more access than
    /// the session that started it.
    #[test]
    fn carries_the_parent_permission_mode() {
        let dir = std::path::Path::new("/s");
        let mut run = spec(dir);
        run.permissions = ChildPermissions {
            preset: Some("read-only".into()),
            rules: Some("bash=deny,edit:src/*=ask".into()),
            ..ChildPermissions::default()
        };
        let args: Vec<String> = ProcessRunner::args(&run)
            .into_iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let end = args.iter().position(|a| a == "--").expect("--");
        assert_eq!(
            &args[end - 4..],
            [
                "--permission-preset",
                "read-only",
                "--permission",
                "bash=deny,edit:src/*=ask",
                "--",
                "-starts with a dash"
            ]
        );
    }

    /// The parent's `--exclude-tools` entries reach the child, added once to its own exclusions.
    #[test]
    fn adds_the_parent_exclusions_to_the_child_exclusions() {
        let dir = std::path::Path::new("/s");
        let mut run = spec(dir);
        run.permissions.exclude_tools = vec!["computer".into(), "bash".into(), "computer_*".into()];
        let args: Vec<String> = ProcessRunner::args(&run)
            .into_iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let at = args
            .iter()
            .position(|a| a == "--exclude-tools")
            .expect("--exclude-tools");
        assert_eq!(args[at + 1], "bash,computer,computer_*");
        assert_eq!(args.iter().filter(|a| *a == "--exclude-tools").count(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runs_and_cancels_a_child() {
        let dir = tempfile::tempdir().expect("tmp");
        let script = dir.path().join("child.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\nfor last; do :; done\nif [ \"$last\" = sleep ]; then sleep 30; fi\necho \"depth=$MHC_TASK_DEPTH id=$MHC_TASK_ID parent=$MAHO_TASK_PARENT_SESSION last=$last\"\necho log >&2\n",
        )
        .expect("script");
        let mut perms = std::fs::metadata(&script).expect("meta").permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&script, perms).expect("chmod");
        let runner = ProcessRunner::new(&script);
        let mut run = spec(dir.path());
        run.prompt = "hello".into();
        run.parent_session = Some("P".into());
        let outcome = runner
            .run(
                &run,
                CancelToken::default(),
                Box::new(|pid| assert!(pid.is_some())),
            )
            .await;
        assert!(outcome.succeeded(), "{outcome:?}");
        let out = std::fs::read_to_string(&run.output_path).expect("out");
        assert_eq!(out.trim(), "depth=1 id=T parent=P last=hello");
        assert_eq!(
            std::fs::read_to_string(&run.log_path).expect("log").trim(),
            "log"
        );

        run.prompt = "sleep".into();
        let cancel = CancelToken::default();
        let stopper = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            stopper.cancel();
        });
        let started = std::time::Instant::now();
        let outcome = runner.run(&run, cancel, Box::new(|_| {})).await;
        assert!(outcome.cancelled);
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
    }

    #[tokio::test]
    async fn missing_executable_is_an_error() {
        let dir = tempfile::tempdir().expect("tmp");
        let runner = ProcessRunner::new(dir.path().join("missing"));
        let outcome = runner
            .run(&spec(dir.path()), CancelToken::default(), Box::new(|_| {}))
            .await;
        assert!(outcome.error.is_some_and(|e| e.contains("cannot start")));
    }
}
