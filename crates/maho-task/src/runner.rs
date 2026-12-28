//! How a child runs. [`TaskRunner`] is the interface; [`ProcessRunner`] runs the child as a
//! non-interactive `mhc -p` process of the current executable, with its own session (so a later run
//! of the same task resumes it), the prompt on stdin, its final answer on stdout redirected to the
//! task's output file and stderr to its log. Behavior spec: `docs/cleanroom/specs/task.md` §3.
use crate::manager::terminate;
use crate::record::TaskRecord;
use crate::settings::{DEPTH_ENV, PARENT_SESSION_ENV, ROOT_SESSION_ENV, TASK_ID_ENV};
use crate::summary::format_elapsed;
use maho_config::allowed_providers::ALLOWED_PROVIDERS_SETTING;
use maho_ext_api::{ChildPermissions, MessageDeliveryReceipt};
use std::ffi::{OsStr, OsString};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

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

/// How long a cancelled child has to stop its commands and servers before it is killed. A print-mode
/// mhc limits its own shutdown to about four seconds.
const STOP_GRACE: Duration = Duration::from_secs(5);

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

/// Watches a running child for silence (`task.stall_notice_ms`): the parent is told once per
/// silence and new activity arms the next notice. The child itself is left alone.
pub(crate) struct StallWatch {
    /// How long the child may be silent (zero = forever).
    limit: Duration,
    active_at: tokio::time::Instant,
    /// Whether the parent was told about the silence since `active_at`.
    told: Arc<AtomicBool>,
}

impl StallWatch {
    /// Watches a child from now on.
    pub fn new(limit: Duration) -> Self {
        Self {
            limit,
            active_at: tokio::time::Instant::now(),
            told: Arc::default(),
        }
    }

    /// The child did something. The next silence gets its own mark, which a late answer to an
    /// earlier notice cannot change.
    pub fn active(&mut self) {
        *self = Self::new(self.limit);
    }

    /// Whether the parent still has to hear about the current silence.
    pub fn due(&self) -> bool {
        !self.limit.is_zero()
            && self.active_at.elapsed() >= self.limit
            && !self.told.load(Ordering::Relaxed)
    }

    /// What the parent is told about the silent run of `record`.
    pub fn notice(&self, record: &TaskRecord) -> String {
        let silent = u64::try_from(self.active_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        let last = record
            .activity
            .as_deref()
            .map(|activity| format!(" (last seen: {activity})"))
            .unwrap_or_default();
        format!(
            "Task {} is still running but has shown no activity for {}{last}. It may be stuck, or waiting for something that takes long. It was not stopped: look at it with task_output (mode `tail`), message it with task_send, or stop it with task_cancel. If it finishes, its result still reaches you.",
            record.id,
            format_elapsed(silent)
        )
    }

    /// Takes the `receipt` of the notice: the parent counts as told unless the send is refused,
    /// which leaves the notice due.
    pub fn sent(&self, receipt: &MessageDeliveryReceipt) {
        self.told.store(true, Ordering::Relaxed);
        let told = Arc::clone(&self.told);
        receipt.on_settled(move |outcome| {
            if outcome.is_err() {
                told.store(false, Ordering::Relaxed);
            }
        });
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
    /// Variables the starting feature adds to the child's environment.
    pub env: std::collections::BTreeMap<String, String>,
    /// Depth of the child (parent depth + 1).
    pub depth: u32,
    /// Where `prompt` is written for the child to read as its stdin.
    pub input_path: PathBuf,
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

    /// Refuses a run whose command line is longer than this system takes. A model scope is part of
    /// the line and an unscoped child would use every model, so nothing is cut or dropped to make
    /// it fit.
    fn check_command_line(&self, spec: &RunSpec, args: &[OsString]) -> Result<(), String> {
        let line = self.leading_args.iter().chain(args);
        let (what, used, unit) = if cfg!(windows) {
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
        };
        if used <= MAX_COMMAND_LINE {
            return Ok(());
        }
        let mut message = format!(
            "The {what} of this child is {used} {unit}, over the {MAX_COMMAND_LINE} this system allows, so the child was not started."
        );
        message.push_str(&match &spec.scoped_models {
            Some(scope) => format!(
                " Its model scope ({} models under {ALLOWED_PROVIDERS_SETTING}) is part of the command line and is neither cut nor dropped, because an unscoped child would use every model.",
                scope.len()
            ),
            None => " Shorten its tool lists or the session's permission rules.".to_owned(),
        });
        Err(message)
    }

    /// The child's command-line arguments (after `leading_args`).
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

/// Stops a cancelled `child`: it is told to end, and killed when it has not after [`STOP_GRACE`].
async fn stop(child: &mut tokio::process::Child) -> Option<ExitStatus> {
    if let Some(pid) = child.id() {
        // Off the runtime threads: on Windows this waits until the tree is ended.
        if let Ok(Err(error)) = tokio::task::spawn_blocking(move || terminate(pid)).await {
            maho_ext_api::diagnostic(&format!("task process {pid} was not told to stop: {error}"));
        }
    }
    if let Ok(status) = tokio::time::timeout(STOP_GRACE, child.wait()).await {
        return status.ok();
    }
    let _ = child.start_kill();
    child.wait().await.ok()
}

/// Writes `prompt` to `path` and opens it for the child to read.
fn prompt_input(path: &Path, prompt: &str) -> std::io::Result<std::fs::File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, prompt)?;
    std::fs::File::open(path)
}

fn open(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::File::create(path)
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
            let args = Self::args(spec);
            if let Err(error) = self.check_command_line(spec, &args) {
                return failed(error);
            }
            // Not an argument: those are limited in length, and other users can list them.
            let stdin = match prompt_input(&spec.input_path, &spec.prompt) {
                Ok(stdin) => stdin,
                Err(error) => return failed(format!("cannot write the task input: {error}")),
            };
            let (stdout, stderr) = match (open(&spec.output_path), open(&spec.log_path)) {
                (Ok(out), Ok(err)) => (out, err),
                (Err(error), _) | (_, Err(error)) => {
                    return failed(format!("cannot create the task output files: {error}"));
                }
            };
            if let Err(error) = std::fs::create_dir_all(&spec.sessions_dir) {
                return failed(format!("cannot create the task session directory: {error}"));
            }
            let mut command = tokio::process::Command::new(&self.exe);
            command
                .args(&self.leading_args)
                .args(&args)
                .current_dir(&spec.cwd)
                .envs(&spec.env)
                .envs(spec.child_env())
                .stdin(Stdio::from(stdin))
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
                () = cancel.cancelled() => RunOutcome {
                    exit_code: stop(&mut child).await.and_then(|status| status.code()),
                    cancelled: true,
                    error: None,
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
            env: std::collections::BTreeMap::new(),
            depth: 1,
            input_path: dir.join("T.input.md"),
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
                "bash"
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
        run.scoped_models = None;
        run.exclude_tools = vec!["t".repeat(MAX_COMMAND_LINE + 1)];
        let outcome = runner
            .run(&run, CancelToken::default(), Box::new(|_| {}))
            .await;
        let error = outcome.error.expect("refused");
        assert!(!error.contains("cannot start"), "{error}");
        assert!(
            !error.contains(ALLOWED_PROVIDERS_SETTING),
            "an unscoped child has no scope to name: {error}"
        );
        run.exclude_tools.clear();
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
        assert_eq!(
            &args[args.len() - 4..],
            [
                "--permission-preset",
                "read-only",
                "--permission",
                "bash=deny,edit:src/*=ask"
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
    fn script(dir: &std::path::Path, text: &str) -> ProcessRunner {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("child.sh");
        std::fs::write(&script, text).expect("script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        ProcessRunner::new(script)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runs_a_child() {
        let dir = tempfile::tempdir().expect("tmp");
        let runner = script(
            dir.path(),
            "#!/bin/sh\necho \"depth=$MHC_TASK_DEPTH id=$MHC_TASK_ID parent=$MAHO_TASK_PARENT_SESSION prompt=$(cat)\"\necho log >&2\n",
        );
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
        assert_eq!(out.trim(), "depth=1 id=T parent=P prompt=hello");
        assert_eq!(
            std::fs::read_to_string(&run.log_path).expect("log").trim(),
            "log"
        );
    }

    /// Runs `text` as the child, cancels it once it has written to its `ready` pipe, and returns
    /// how the run ended.
    #[cfg(unix)]
    async fn cancel_when_ready(dir: &std::path::Path, text: &str) -> RunOutcome {
        let ready = dir.join("ready");
        let made = std::process::Command::new("mkfifo")
            .arg(&ready)
            .status()
            .expect("mkfifo");
        assert!(made.success());
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        // A plain thread: the runtime would wait for a blocking task when the child never opens
        // the pipe.
        std::thread::spawn(move || {
            let _ = ready_tx.send(std::fs::read_to_string(ready));
        });
        let runner = script(dir, text);
        let run = spec(dir);
        let cancel = CancelToken::default();
        let outcome = runner.run(&run, cancel.clone(), Box::new(|_| {}));
        tokio::pin!(outcome);
        tokio::select! {
            ended = &mut outcome => panic!("the child ended by itself: {ended:?}"),
            line = ready_rx => {
                assert_eq!(line.expect("reader").expect("read"), "ready\n");
            }
        }
        cancel.cancel();
        outcome.await
    }

    /// A cancelled child gets the chance to stop what it started.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_cancelled_child_cleans_up_before_it_ends() {
        let dir = tempfile::tempdir().expect("tmp");
        let outcome = cancel_when_ready(
            dir.path(),
            "#!/bin/sh\ntrap 'kill \"$job\"; echo stopped > stopped; exit 143' TERM\nsleep 600 &\njob=$!\necho ready > ready\nwait\n",
        )
        .await;
        assert!(outcome.cancelled);
        assert_eq!(outcome.exit_code, Some(143));
        let marker = std::fs::read_to_string(dir.path().join("stopped")).expect("marker");
        assert_eq!(marker, "stopped\n");
    }

    /// A child that does not react is ended after [`STOP_GRACE`]; the paused clock skips the wait.
    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn a_cancelled_child_that_does_not_react_still_ends() {
        let dir = tempfile::tempdir().expect("tmp");
        let outcome = cancel_when_ready(
            dir.path(),
            "#!/bin/sh\ntrap '' TERM\necho ready > ready\nexec sleep 600\n",
        )
        .await;
        assert!(outcome.cancelled);
        assert_eq!(outcome.exit_code, None, "ended by a signal");
    }

    /// A runner whose child is this test program, running only [`probe_child`]. The generated
    /// arguments follow `--`, where the test harness takes them for names of further tests.
    fn probe_runner() -> ProcessRunner {
        ProcessRunner {
            exe: std::env::current_exe().expect("exe"),
            leading_args: ["--exact", "--nocapture", "runner::tests::probe_child", "--"]
                .map(OsString::from)
                .into(),
        }
    }

    const STDIN_PROBE: &str = "runner-stdin-probe";
    #[cfg(windows)]
    const TREE_PROBE: &str = "runner-tree-probe";

    /// The child side of the tests below; does nothing in a normal test run.
    #[test]
    fn probe_child() {
        let role = std::env::var(TASK_ID_ENV).unwrap_or_default();
        if role == STDIN_PROBE {
            let mut received = std::fs::File::create("received.md").expect("file");
            std::io::copy(&mut std::io::stdin(), &mut received).expect("copy");
        }
        #[cfg(windows)]
        if role == TREE_PROBE {
            use std::io::Read;
            let mut port = String::new();
            std::io::stdin().read_to_string(&mut port).expect("port");
            let port: u16 = port.trim().parse().expect("port number");
            let mut connection =
                std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
            // The first child starts one more, which finds itself at the greater depth.
            let first = std::env::var(DEPTH_ENV).as_deref() == Ok("1");
            let grandchild = first.then(|| {
                let input = std::fs::File::open("T.input.md").expect("input");
                std::process::Command::new(std::env::current_exe().expect("exe"))
                    .args(["--exact", "--nocapture", "runner::tests::probe_child"])
                    .env(DEPTH_ENV, "2")
                    .stdin(input)
                    .spawn()
                    .expect("grandchild")
            });
            // The test never writes: this ends only with the process.
            let _ = std::io::copy(&mut connection, &mut std::io::sink());
            if let Some(mut grandchild) = grandchild {
                let _ = grandchild.wait();
            }
        }
    }

    /// A prompt longer than any command line reaches the child whole.
    #[tokio::test]
    async fn a_long_prompt_reaches_the_child() {
        let dir = tempfile::tempdir().expect("tmp");
        let mut run = spec(dir.path());
        run.task_id = STDIN_PROBE.into();
        run.prompt = "/skill:x \u{d55c} \"%PATH%\"\n".repeat(200 * 1024 / 20);
        assert!(run.prompt.len() > 200 * 1024);
        let outcome = probe_runner()
            .run(&run, CancelToken::default(), Box::new(|_| {}))
            .await;
        let log = std::fs::read_to_string(&run.log_path).expect("log");
        assert!(outcome.succeeded(), "{outcome:?}: {log}");
        let received = std::fs::read_to_string(dir.path().join("received.md")).expect("received");
        assert!(received == run.prompt, "{} bytes", received.len());
    }

    /// Cancelling ends what the child started too.
    #[cfg(windows)]
    #[tokio::test]
    async fn cancelling_ends_the_whole_tree() {
        use std::io::Read;
        const LIMIT: std::time::Duration = std::time::Duration::from_secs(60);
        let dir = tempfile::tempdir().expect("tmp");
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("listen");
        let mut run = spec(dir.path());
        run.task_id = TREE_PROBE.into();
        run.prompt = listener.local_addr().expect("address").port().to_string();
        let (tree_tx, tree_rx) = tokio::sync::oneshot::channel();
        // A plain thread: the runtime would wait for a blocking task that never gets a connection.
        std::thread::spawn(move || {
            let accept = || listener.accept().expect("accept").0;
            let _ = tree_tx.send([accept(), accept()]);
        });
        let runner = probe_runner();
        let cancel = CancelToken::default();
        let outcome = runner.run(&run, cancel.clone(), Box::new(|_| {}));
        tokio::pin!(outcome);
        let tree = tokio::select! {
            ended = &mut outcome => panic!("the child ended by itself: {ended:?}"),
            tree = tokio::time::timeout(LIMIT, tree_rx) => tree.expect("in time").expect("tree"),
        };
        cancel.cancel();
        assert!(outcome.await.cancelled);
        for mut connection in tree {
            connection.set_read_timeout(Some(LIMIT)).expect("limit");
            // The end of a process closes or resets its connection.
            match connection.read(&mut [0]) {
                Ok(read) => assert_eq!(read, 0),
                Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::ConnectionReset),
            }
        }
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
