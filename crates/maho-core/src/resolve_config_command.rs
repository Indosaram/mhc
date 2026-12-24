//! Port of senpi packages/coding-agent/src/core/resolve-config-command.ts.
//!
//! Runs a !command config value (credential helper, header broker) off the event loop. Every wait
//! is asynchronous: an RPC host runs every session on one loop, so a blocking spawn or backoff
//! freezes every other session.

use std::process::Stdio;
use std::time::Duration;

use maho_tools::shell::{kill_process_tree, track_detached_child_pid, untrack_detached_child_pid};
use tokio::io::AsyncReadExt;
use tokio::process::Child;

const COMMAND_EXECUTION_MAX_ATTEMPTS: usize = 3;
const COMMAND_EXECUTION_BACKOFF_MS: [u64; 2] = [250, 1000];
const COMMAND_TIMEOUT_MS: u64 = 10_000;
const COMMAND_MAX_OUTPUT_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutcome {
    /// Separates "the shell ran and produced nothing" from "the shell is missing".
    pub executed: bool,
    pub value: Option<String>,
}

/// A command and everything it started: its process group on Unix, its process tree on Windows.
///
/// Dropping it before the shell has been waited for ends all of them, as a helper that hangs is
/// usually a child of the shell. It has its own group, so an interrupt in the terminal does not reach
/// it: while it runs it is tracked, and mhc ends it on shutdown. What a finished command left running
/// is kept.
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

async fn run_command_process(
    command: &str,
    env: &[(String, String)],
    deadline: impl Future<Output = ()>,
) -> CommandOutcome {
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
        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.arg("-c").arg(command);
        cmd
    };
    process
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .stdin(Stdio::null());
    for (key, value) in env {
        process.env(key, value);
    }
    process.env_remove("__PI_INTERNAL_SPAWN");
    #[cfg(unix)]
    process.process_group(0);
    let mut tree = match process.spawn() {
        Ok(child) => CommandTree::new(child),
        Err(error) => {
            return CommandOutcome {
                executed: error.kind() != std::io::ErrorKind::NotFound,
                value: None,
            };
        }
    };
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

    let settled = tokio::select! {
        value = finished => value,
        () = deadline => None,
    };
    let value = match settled {
        Some(value) => value,
        None => {
            // Ending a process tree on Windows can take seconds.
            let _panicked = tokio::task::spawn_blocking(move || drop(tree)).await;
            None
        }
    };
    CommandOutcome {
        executed: true,
        value,
    }
}

async fn execute_command_once(command: &str, env: &[(String, String)]) -> Option<String> {
    let deadline = tokio::time::sleep(Duration::from_millis(COMMAND_TIMEOUT_MS));
    run_command_process(command, env, deadline).await.value
}

/// Executes a !command config value, retrying a transient failure with an awaited backoff.
pub async fn run_config_command(command_config: &str, env: &[(String, String)]) -> Option<String> {
    let command = command_config.strip_prefix('!').unwrap_or(command_config);
    for attempt in 0..COMMAND_EXECUTION_MAX_ATTEMPTS {
        if let Some(value) = execute_command_once(command, env).await {
            return Some(value);
        }
        if let Some(backoff) = COMMAND_EXECUTION_BACKOFF_MS.get(attempt) {
            tokio::time::sleep(Duration::from_millis(*backoff)).await;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_command_that_prints_a_value_returns_it() {
        assert_eq!(
            run_config_command("!echo token-value", &[])
                .await
                .as_deref(),
            Some("token-value")
        );
    }

    #[tokio::test]
    async fn a_command_that_prints_nothing_returns_none() {
        let cmd = if cfg!(windows) { "!rem" } else { "!true" };
        assert_eq!(run_config_command(cmd, &[]).await, None);
    }

    #[tokio::test]
    async fn a_failing_command_returns_none() {
        assert_eq!(run_config_command("!exit 1", &[]).await, None);
    }

    #[tokio::test]
    async fn a_command_reads_the_passed_environment() {
        let env = vec![("MAHO_TEST_KEY".to_owned(), "env-value".to_owned())];
        let cmd = if cfg!(windows) {
            "!echo %MAHO_TEST_KEY%"
        } else {
            "!printenv MAHO_TEST_KEY"
        };
        assert_eq!(
            run_config_command(cmd, &env).await.as_deref(),
            Some("env-value")
        );
    }

    #[cfg(unix)]
    mod process_group {
        use super::*;
        use std::io::{BufRead, Read};
        use tokio::sync::oneshot;

        const BOUND: Duration = Duration::from_secs(20);

        /// A child of the command's shell. It alone holds the write end of a FIFO, so the end of that
        /// FIFO is the end of the child.
        struct ShellChild {
            command: String,
            started: oneshot::Receiver<()>,
            ended: oneshot::Receiver<()>,
            _dir: tempfile::TempDir,
        }

        fn shell_child(before: &str) -> ShellChild {
            let dir = tempfile::tempdir().expect("tempdir");
            let fifo = dir.path().join("alive");
            nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).expect("mkfifo");
            let command = format!(
                "{before}(echo started; exec sleep 60) >'{}' & wait",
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
                command,
                started,
                ended,
                _dir: dir,
            }
        }

        #[tokio::test]
        async fn the_deadline_ends_the_children_of_the_shell() {
            // The second command has closed its output, so only its exit is waited for.
            for before in ["", "exec >&-; "] {
                let child = shell_child(before);
                let started = child.started;
                let deadline = async move { started.await.expect("the child starts") };
                let outcome =
                    tokio::time::timeout(BOUND, run_command_process(&child.command, &[], deadline))
                        .await
                        .expect("the command settles");
                assert_eq!(
                    outcome,
                    CommandOutcome {
                        executed: true,
                        value: None
                    }
                );
                tokio::time::timeout(BOUND, child.ended)
                    .await
                    .expect("the child of the shell ends")
                    .expect("the reader reports the end");
            }
        }

        #[tokio::test]
        async fn a_caller_that_stops_waiting_ends_the_children_of_the_shell() {
            let child = shell_child("");
            let run = run_command_process(&child.command, &[], std::future::pending());
            tokio::time::timeout(BOUND, async {
                tokio::select! {
                    outcome = run => panic!("the command ended by itself: {outcome:?}"),
                    started = child.started => started.expect("the child starts"),
                }
            })
            .await
            .expect("the child starts in time");
            tokio::time::timeout(BOUND, child.ended)
                .await
                .expect("the child of the shell ends")
                .expect("the reader reports the end");
        }
    }
}
