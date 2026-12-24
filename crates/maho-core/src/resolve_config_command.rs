//! Port of senpi packages/coding-agent/src/core/resolve-config-command.ts.
//!
//! Runs a !command config value (credential helper, header broker) off the event loop. Every wait
//! is asynchronous: an RPC host runs every session on one loop, so a blocking spawn or backoff
//! freezes every other session.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::process::Stdio;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use maho_tools::shell::{kill_process_tree, track_detached_child_pid, untrack_detached_child_pid};
use tokio::io::AsyncReadExt;
use tokio::process::Child;

const COMMAND_EXECUTION_MAX_ATTEMPTS: usize = 3;
const COMMAND_EXECUTION_BACKOFF_MS: [u64; 2] = [250, 1000];
/// A command that asks for a password needs time for the answer, and gets only this one attempt.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
const COMMAND_MAX_OUTPUT_BYTES: usize = 1024 * 1024;

/// A command and the environment it is given on top of that of the process.
type Helper = (String, BTreeMap<String, String>);

fn helper(command_config: &str, env: Option<&HashMap<String, String>>) -> Helper {
    (
        command_config.trim_start_matches('!').to_owned(),
        env.into_iter()
            .flatten()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect(),
    )
}

/// The helpers that ran into the deadline. None of them is started again in this process: each
/// start would make the user wait as long, or ask again. With another environment the same command
/// may ask for another account, so it is another helper.
static TIMED_OUT: LazyLock<Mutex<BTreeSet<Helper>>> = LazyLock::new(Mutex::default);

fn timed_out() -> MutexGuard<'static, BTreeSet<Helper>> {
    TIMED_OUT.lock().unwrap_or_else(PoisonError::into_inner)
}

fn describe_timeout(command: &str) -> String {
    format!(
        "{command} (it did not finish within {} s, so it was ended and is not started again. Run it in a terminal to see what it waits for, then start {} again)",
        COMMAND_TIMEOUT.as_secs(),
        crate::config::app_command()
    )
}

/// Why `command_config` has no value in `env` when it ran into the deadline, and what to do about it.
pub(crate) fn command_timeout_report(
    command_config: &str,
    env: Option<&HashMap<String, String>>,
) -> Option<String> {
    let helper = helper(command_config, env);
    let known = timed_out().contains(&helper);
    known.then(|| describe_timeout(&helper.0))
}

/// The report of every command that ran into the deadline.
pub(crate) fn command_timeout_reports() -> Vec<String> {
    let commands: BTreeSet<String> = timed_out()
        .iter()
        .map(|(command, _)| command.clone())
        .collect();
    commands
        .iter()
        .map(|command| describe_timeout(command))
        .collect()
}

enum Attempt {
    Value(String),
    Failed,
    TimedOut,
}

/// A command and everything it started.
///
/// Dropping it before the shell has been waited for ends all of them, as a helper that hangs is
/// usually a child of the shell. The command stays in the process group of mhc: only there can it
/// ask for a password on the terminal, and only there does Ctrl+C reach it while mhc does not listen
/// for signals yet. While it runs it is tracked, so mhc ends it on shutdown. What a finished command
/// left running is kept.
struct CommandTree {
    child: Child,
    pid: Option<i32>,
}

impl CommandTree {
    fn new(child: Child) -> Self {
        let pid = child.id().and_then(|pid| i32::try_from(pid).ok());
        if let Some(pid) = pid {
            track_detached_child_pid(pid);
        }
        Self { child, pid }
    }
}

impl Drop for CommandTree {
    fn drop(&mut self) {
        let Some(pid) = self.pid else { return };
        // The id is there only until the child is reaped, so it cannot name another process.
        if self.child.id().is_some() {
            kill_process_tree(pid);
        }
        untrack_detached_child_pid(pid);
    }
}

async fn execute_command_once(command: &str, env: Option<&HashMap<String, String>>) -> Attempt {
    // cmd.exe takes the command verbatim; Rust's argv quoting (`\"`) would corrupt inner quotes.
    #[cfg(windows)]
    let mut process = {
        let comspec = std::env::var("ComSpec").unwrap_or_else(|_| "cmd.exe".to_string());
        let mut cmd = tokio::process::Command::new(comspec);
        cmd.args(["/d", "/s", "/c"])
            .raw_arg(format!("\"{command}\""));
        cmd
    };
    #[cfg(not(windows))]
    let mut process = {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c").arg(command);
        cmd
    };
    process
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .stdin(Stdio::null());
    if let Some(env) = env {
        process.envs(env);
    }
    process.env_remove("__PI_INTERNAL_SPAWN");
    let Ok(child) = process.spawn() else {
        return Attempt::Failed;
    };
    let mut tree = CommandTree::new(child);
    let mut stdout = tree.child.stdout.take();
    let finished = async {
        let mut buffer = Vec::new();
        if let Some(stdout) = stdout.as_mut() {
            let mut chunk = vec![0u8; 8192];
            loop {
                match stdout.read(&mut chunk).await {
                    Ok(0) => break,
                    Ok(count) => {
                        buffer.extend_from_slice(&chunk[..count]);
                        if buffer.len() > COMMAND_MAX_OUTPUT_BYTES {
                            return None;
                        }
                    }
                    Err(_) => break,
                }
            }
        }
        let succeeded = tree.child.wait().await.is_ok_and(|status| status.success());
        let text = String::from_utf8_lossy(&buffer).trim().to_owned();
        Some((succeeded && !text.is_empty()).then_some(text))
    };

    let ended = match tokio::time::timeout(COMMAND_TIMEOUT, finished).await {
        Ok(Some(value)) => return value.map_or(Attempt::Failed, Attempt::Value),
        // Too much output.
        Ok(None) => Attempt::Failed,
        Err(_) => Attempt::TimedOut,
    };
    // Ending a process tree on Windows can take seconds.
    let _panicked = tokio::task::spawn_blocking(move || drop(tree)).await;
    ended
}

/// Executes a !command config value, retrying a transient failure with an awaited backoff. The
/// deadline is final: [`command_timeout_report`] then tells it from other failures.
pub(crate) async fn run_config_command(
    command_config: &str,
    env: Option<&HashMap<String, String>>,
) -> Option<String> {
    let helper = helper(command_config, env);
    if timed_out().contains(&helper) {
        return None;
    }
    for attempt in 0..COMMAND_EXECUTION_MAX_ATTEMPTS {
        match execute_command_once(&helper.0, env).await {
            Attempt::Value(value) => return Some(value),
            Attempt::Failed => {}
            Attempt::TimedOut => {
                timed_out().insert(helper);
                return None;
            }
        }
        if let Some(backoff) = COMMAND_EXECUTION_BACKOFF_MS.get(attempt) {
            tokio::time::sleep(Duration::from_millis(*backoff)).await;
        }
    }
    None
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::resolve_config_value::{
        resolve_config_value_or_throw, resolve_config_value_uncached,
    };
    use std::io::{BufRead, Read};
    use tokio::sync::oneshot;

    const BOUND: Duration = Duration::from_secs(20);

    /// A child of the command's shell. It alone holds the write end of a FIFO, so the end of that
    /// FIFO is the end of the child.
    struct ShellChild {
        config: String,
        started: oneshot::Receiver<()>,
        ended: oneshot::Receiver<()>,
        _dir: tempfile::TempDir,
    }

    fn shell_child(before: &str) -> ShellChild {
        let dir = tempfile::tempdir().expect("tempdir");
        let fifo = dir.path().join("alive");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).expect("mkfifo");
        let config = format!(
            "!{before}(echo started; exec sleep 60) >'{}' & wait",
            fifo.display()
        );
        let (send_started, started) = oneshot::channel();
        let (send_ended, ended) = oneshot::channel();
        std::thread::spawn(move || {
            let file = std::fs::File::open(&fifo).expect("open the FIFO");
            let mut reader = std::io::BufReader::new(file);
            let mut line = String::new();
            reader.read_line(&mut line).expect("read the first line");
            assert_eq!(line, "started\n");
            send_started.send(()).expect("the test waits for the start");
            reader
                .read_to_end(&mut Vec::new())
                .expect("read to the end");
            send_ended.send(()).expect("the test waits for the end");
        });
        ShellChild {
            config,
            started,
            ended,
            _dir: dir,
        }
    }

    async fn ends(child: oneshot::Receiver<()>) {
        tokio::time::timeout(BOUND, child)
            .await
            .expect("the child of the shell ends")
            .expect("the reader reports the end");
    }

    #[tokio::test]
    async fn the_deadline_ends_the_children_of_the_shell() {
        // The second command has closed its output, so only its exit is waited for.
        for before in ["", "exec >&-; "] {
            let child = shell_child(before);
            let mut run = std::pin::pin!(resolve_config_value_uncached(&child.config, None));
            tokio::select! {
                value = &mut run => panic!("the command ended by itself: {value:?}"),
                started = child.started => started.expect("the child starts"),
            }
            // From here the clock jumps to the next timer, so the command times out at once.
            tokio::time::pause();
            assert_eq!(run.await, None);
            tokio::time::resume();
            ends(child.ended).await;
        }
    }

    #[tokio::test]
    async fn a_command_that_timed_out_is_reported_and_not_started_again() {
        let dir = tempfile::tempdir().expect("tempdir");
        let starts = dir.path().join("starts");
        let child = shell_child(&format!(
            "[ -z \"$READY\" ] || {{ echo key; exit; }}; echo start >>'{}'; ",
            starts.display()
        ));
        let mut run = std::pin::pin!(resolve_config_value_or_throw(
            &child.config,
            "API key",
            None
        ));
        tokio::select! {
            value = &mut run => panic!("the command ended by itself: {value:?}"),
            started = child.started => started.expect("the child starts"),
        }
        tokio::time::pause();
        let first = run.await.expect_err("the command timed out");
        tokio::time::resume();
        ends(child.ended).await;
        assert!(first.starts_with("Failed to resolve API key from shell command: "));
        assert!(first.contains("did not finish within 30 s"), "{first}");
        // The second use neither waits nor starts it.
        let second = resolve_config_value_or_throw(&child.config, "API key", None).await;
        assert_eq!(second, Err(first));
        // With an environment of its own it is another helper, which may well answer.
        let env = HashMap::from([("READY".to_owned(), "yes".to_owned())]);
        let other = resolve_config_value_or_throw(&child.config, "API key", Some(&env)).await;
        assert_eq!(other.as_deref(), Ok("key"));
        let started = std::fs::read_to_string(&starts).expect("starts");
        assert_eq!(started, "start\n");
    }

    #[tokio::test]
    async fn a_caller_that_stops_waiting_ends_the_children_of_the_shell() {
        let child = shell_child("");
        tokio::select! {
            value = resolve_config_value_uncached(&child.config, None) => {
                panic!("the command ended by itself: {value:?}")
            }
            started = child.started => started.expect("the child starts"),
        }
        ends(child.ended).await;
    }
}
