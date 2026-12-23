//! Spec §5: binary lookup, running a formatter command, line counts, and sharing one run per path.
use crate::detect::FormatterKind;
use maho_lsp::client::ServerTree;
use maho_support::{ProgramSearch, find_program};
use std::collections::HashMap;
use std::ffi::OsString;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::OnceCell;

/// Result of formatting one file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunOutcome {
    Unchanged,
    /// The file changed on disk; `formatter` is the name shown to the model.
    Formatted {
        formatter: String,
        added: usize,
        removed: usize,
    },
    /// The formatter binary was not found, could not be spawned, or waiting on it failed.
    Missing,
}

/// How a command ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Exit {
    Success,
    Failure,
    TimedOut,
    /// Not spawnable, or waiting on it failed.
    Broken,
}

/// Process environment of the engine: where binaries are looked up, the user's home, and counters
/// of the processes spawned (observable by callers and tests).
#[derive(Debug, Default)]
pub struct Host {
    /// Replaces `PATH` when set.
    pub search_path: Option<Vec<PathBuf>>,
    /// Replaces the user's home directory when set.
    pub home: Option<PathBuf>,
    processes: AtomicUsize,
    formatter_runs: AtomicUsize,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Host {
    pub fn new(search_path: Option<Vec<PathBuf>>, home: Option<PathBuf>) -> Self {
        Self {
            search_path,
            home,
            ..Self::default()
        }
    }

    /// Every child process spawned (formatters, `git`, Bun probes).
    pub fn processes(&self) -> usize {
        self.processes.load(Ordering::SeqCst)
    }

    /// Formatter commands spawned on a file.
    pub fn formatter_runs(&self) -> usize {
        self.formatter_runs.load(Ordering::SeqCst)
    }

    /// The user's home directory.
    pub fn home_dir(&self) -> Option<PathBuf> {
        self.home.clone().or_else(maho_support::home_dir)
    }

    /// Project-local tool directories from `cwd` upwards (the LSP installer's bases), then `PATH`.
    /// The project-local directories belong to the checkout, so they are searched only when the
    /// person trusts the project; otherwise only `PATH` (or the fixed search path) is used.
    pub fn resolve_binary(
        &self,
        cwd: &Path,
        program: &str,
        project_trusted: bool,
    ) -> Option<PathBuf> {
        let search = ProgramSearch {
            env: &|name| std::env::var_os(name),
            cwd,
            windows: cfg!(windows),
        };
        self.resolve_binary_with(program, project_trusted, &search)
    }

    /// [`Host::resolve_binary`] for `search.cwd` with the lookup rules and environment of
    /// `search`.
    pub fn resolve_binary_with(
        &self,
        program: &str,
        project_trusted: bool,
        search: &ProgramSearch<'_>,
    ) -> Option<PathBuf> {
        // `./` makes the shared lookup check one directory instead of `PATH`.
        let local_name = format!("./{program}");
        let find_in = |directory: &Path| {
            let search = ProgramSearch {
                env: search.env,
                cwd: directory,
                windows: search.windows,
            };
            find_program(&local_name, &search)
        };
        let in_project = || {
            search
                .cwd
                .ancestors()
                .flat_map(maho_lsp::config::additional_path_bases)
                .find_map(|directory| find_in(&directory))
        };
        project_trusted
            .then(in_project)
            .flatten()
            .or_else(|| match &self.search_path {
                Some(paths) => paths.iter().find_map(|directory| find_in(directory)),
                None => find_program(program, search),
            })
    }

    /// Runs `program args` in `cwd` with all stdio discarded; killed after `timeout`, together with
    /// the processes it started (npm programs run behind a `cmd.exe` wrapper on Windows).
    pub async fn run(
        &self,
        program: &Path,
        args: &[OsString],
        cwd: &Path,
        timeout: Duration,
    ) -> Exit {
        let mut command = tokio::process::Command::new(program);
        command
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        self.processes.fetch_add(1, Ordering::SeqCst);
        let Ok(mut tree) = ServerTree::spawn(&mut command) else {
            return Exit::Broken;
        };
        match tokio::time::timeout(timeout, tree.child.wait()).await {
            Ok(Ok(status)) if status.success() => Exit::Success,
            Ok(Ok(_)) => Exit::Failure,
            Ok(Err(_)) => Exit::Broken,
            Err(_) => {
                tree.kill();
                let _ = tree.child.wait().await;
                Exit::TimedOut
            }
        }
    }

    /// Runs `program args` in `cwd` with `input` on stdin and stderr discarded; killed after
    /// `timeout`. The exit code and stdout of a process that ended by itself; `None` when it could
    /// not be spawned, ended on a signal or timed out.
    pub async fn run_with_input(
        &self,
        program: &Path,
        args: &[OsString],
        cwd: &Path,
        input: Vec<u8>,
        timeout: Duration,
    ) -> Option<(i32, Vec<u8>)> {
        let mut command = tokio::process::Command::new(program);
        command
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        self.processes.fetch_add(1, Ordering::SeqCst);
        let mut tree = ServerTree::spawn(&mut command).ok()?;
        let mut stdin = tree.child.stdin.take()?;
        let mut stdout = tree.child.stdout.take()?;
        // Feeding stdin from its own task keeps a child that answers before it has read all of it
        // from stalling on a full pipe; closing stdin at the end of the task is the end of input.
        tokio::spawn(async move {
            let _ = stdin.write_all(&input).await;
        });
        let exchange = async {
            let mut output = Vec::new();
            stdout.read_to_end(&mut output).await.ok()?;
            let status = tree.child.wait().await.ok()?;
            Some((status, output))
        };
        match tokio::time::timeout(timeout, exchange).await {
            Ok(Some((status, output))) => status.code().map(|code| (code, output)),
            Ok(None) => None,
            Err(_) => {
                tree.kill();
                let _ = tree.child.wait().await;
                None
            }
        }
    }

    /// Spec §5 steps 2-5: the CLI formatter of `kind` (`program args file`) on `file`;
    /// `project_trusted` as in [`Host::resolve_binary`].
    pub async fn format_with_cli(
        &self,
        kind: FormatterKind,
        file: &Path,
        cwd: &Path,
        timeout: Duration,
        project_trusted: bool,
    ) -> RunOutcome {
        let (program, args) = kind.command();
        let name = kind.name();
        let Some(binary) = self.resolve_binary(cwd, program, project_trusted) else {
            return RunOutcome::Missing;
        };
        let Ok(before) = std::fs::read(file) else {
            return RunOutcome::Unchanged;
        };
        let mut argv: Vec<OsString> = args.iter().map(OsString::from).collect();
        argv.push(file.as_os_str().to_owned());
        self.formatter_runs.fetch_add(1, Ordering::SeqCst);
        match self.run(&binary, &argv, cwd, timeout).await {
            Exit::Broken => RunOutcome::Missing,
            Exit::Failure | Exit::TimedOut => {
                restore(file, &before);
                RunOutcome::Unchanged
            }
            Exit::Success => match std::fs::read(file) {
                Ok(after) if after != before => {
                    let (added, removed) = line_delta(&before, &after);
                    RunOutcome::Formatted {
                        formatter: name.to_owned(),
                        added,
                        removed,
                    }
                }
                _ => RunOutcome::Unchanged,
            },
        }
    }
}

fn restore(file: &Path, before: &[u8]) {
    if std::fs::read(file).ok().as_deref() != Some(before) {
        let _ = std::fs::write(file, before);
    }
}

/// Number of `\n`-separated segments (a trailing newline adds one).
pub fn line_count(bytes: &[u8]) -> usize {
    bytes.iter().filter(|byte| **byte == b'\n').count() + 1
}

/// `(added, removed)` lines between two contents.
pub fn line_delta(before: &[u8], after: &[u8]) -> (usize, usize) {
    let (before, after) = (line_count(before), line_count(after));
    (after.saturating_sub(before), before.saturating_sub(after))
}

type Slot = Arc<OnceCell<RunOutcome>>;

/// One in-flight run per absolute path: concurrent callers share the first caller's result; a
/// cancelled run lets the next caller run its own.
#[derive(Debug, Default)]
pub struct SharedRuns {
    slots: Mutex<HashMap<PathBuf, Slot>>,
}

impl SharedRuns {
    pub async fn run<F>(&self, path: &Path, work: F) -> RunOutcome
    where
        F: Future<Output = RunOutcome>,
    {
        let slot = Arc::clone(lock(&self.slots).entry(path.to_path_buf()).or_default());
        let outcome = slot.get_or_init(|| work).await.clone();
        let mut slots = lock(&self.slots);
        if slots
            .get(path)
            .is_some_and(|current| Arc::ptr_eq(current, &slot))
        {
            slots.remove(path);
        }
        outcome
    }

    /// Paths with a run in flight (or abandoned by a cancelled caller).
    pub fn pending(&self) -> usize {
        lock(&self.slots).len()
    }
}
