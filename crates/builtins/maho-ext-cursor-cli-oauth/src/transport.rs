use crate::{
    spawn_args::{CursorCliArgsInput, build_cursor_cli_args},
    stream_parser::CursorCliStreamParser,
};
use maho_ai::utils::abort::{AbortController, AbortSignal};
#[cfg(unix)]
use nix::{
    errno::Errno,
    sys::signal::{Signal, killpg},
    unistd::Pid,
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{mpsc, oneshot},
};

pub const MAX_CURSOR_CLI_PROMPT_BYTES: usize = 130000;
pub const CURSOR_CLI_ABORT_GRACE_MS: u64 = 5000;
#[derive(Debug)]
pub enum TransportError {
    PromptTooLarge {
        actual_bytes: usize,
        limit_bytes: usize,
    },
    Aborted,
    Io(std::io::Error),
    #[cfg(unix)]
    Signal(Errno),
}
impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PromptTooLarge {
                actual_bytes,
                limit_bytes,
            } => write!(
                f,
                "Cursor CLI prompt is {actual_bytes} bytes; the limit is {limit_bytes} bytes"
            ),
            Self::Aborted => f.write_str("Cursor CLI invocation aborted"),
            Self::Io(error) => error.fmt(f),
            #[cfg(unix)]
            Self::Signal(error) => error.fmt(f),
        }
    }
}
impl std::error::Error for TransportError {}
pub enum TransportOutcome {
    Completed {
        exit_code: Option<i32>,
        signal: Option<i32>,
        stderr: String,
    },
    Aborted,
}
pub struct TransportHandle {
    pub pid: u32,
    pub events: mpsc::UnboundedReceiver<Result<Value, TransportError>>,
    pub completed: oneshot::Receiver<Result<TransportOutcome, TransportError>>,
    abort: AbortController,
}
impl TransportHandle {
    pub fn abort(&self) {
        self.abort.abort(None);
    }
}
#[cfg(unix)]
fn signal_group(pid: i32, signal: Signal) -> Result<(), TransportError> {
    match killpg(Pid::from_raw(pid), signal) {
        Ok(()) | Err(Errno::ESRCH) => Ok(()),
        Err(error) => Err(TransportError::Signal(error)),
    }
}
pub fn spawn_cursor_cli(
    executable: &Path,
    args: CursorCliArgsInput<'_>,
    account_home: &str,
    cwd: &Path,
    environment: &BTreeMap<String, String>,
    signal: Option<AbortSignal>,
) -> Result<TransportHandle, TransportError> {
    if args.prompt.len() > MAX_CURSOR_CLI_PROMPT_BYTES {
        return Err(TransportError::PromptTooLarge {
            actual_bytes: args.prompt.len(),
            limit_bytes: MAX_CURSOR_CLI_PROMPT_BYTES,
        });
    }
    if signal.as_ref().is_some_and(AbortSignal::aborted) {
        return Err(TransportError::Aborted);
    }
    let prompt = args.prompt.to_owned();
    let mut command =
        crate::executable::cursor_agent_command(executable, account_home, environment);
    command
        .args(build_cursor_cli_args(args))
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn().map_err(TransportError::Io)?;
    let pid = child.id().ok_or_else(|| {
        TransportError::Io(std::io::Error::other(
            "cursor-agent spawned without a process id",
        ))
    })?;
    #[cfg(unix)]
    let group =
        i32::try_from(pid).map_err(|error| TransportError::Io(std::io::Error::other(error)))?;
    let mut stdin = child.stdin.take().ok_or_else(|| {
        TransportError::Io(std::io::Error::other("cursor-agent stdin unavailable"))
    })?;
    let mut stdout = child.stdout.take().ok_or_else(|| {
        TransportError::Io(std::io::Error::other("cursor-agent stdout unavailable"))
    })?;
    let mut stderr = child.stderr.take().ok_or_else(|| {
        TransportError::Io(std::io::Error::other("cursor-agent stderr unavailable"))
    })?;
    let (sender, events) = mpsc::unbounded_channel();
    let (done, completed) = oneshot::channel();
    let abort = AbortController::new();
    let requested = abort.signal();
    tokio::spawn(async move {
        // Written while the output is read: cursor-agent may fill its pipes before it reads.
        let mut send_prompt = Box::pin(async move {
            stdin.write_all(prompt.as_bytes()).await?;
            stdin.flush().await?;
            // The end of the input is what ends the prompt.
            drop(stdin);
            Ok::<_, std::io::Error>(())
        });
        let mut prompt_open = true;
        let mut parser = CursorCliStreamParser::new(Default::default());
        let mut error_bytes = Vec::new();
        let mut out = [0u8; 8192];
        let mut err = [0u8; 8192];
        let mut out_open = true;
        let mut err_open = true;
        let mut aborted = false;
        let mut failure = None;
        let mut status = None;
        let mut deadline = Box::pin(tokio::time::sleep(Duration::from_millis(
            CURSOR_CLI_ABORT_GRACE_MS,
        )));
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut escalated = false;
        loop {
            tokio::select! {
                _ = async { if let Some(signal)=&signal { signal.cancelled().await } else { std::future::pending::<()>().await } }, if !aborted => {
                    aborted=true;
                    #[cfg(unix)]
                    { failure=signal_group(group,Signal::SIGTERM).err(); deadline.as_mut().reset(tokio::time::Instant::now()+Duration::from_millis(CURSOR_CLI_ABORT_GRACE_MS)); }
                    // No process group to signal here: leave the loop and kill the child below.
                    #[cfg(not(unix))]
                    { break; }
                }
                _ = requested.cancelled(), if !aborted => {
                    aborted=true;
                    #[cfg(unix)]
                    { failure=signal_group(group,Signal::SIGTERM).err(); deadline.as_mut().reset(tokio::time::Instant::now()+Duration::from_millis(CURSOR_CLI_ABORT_GRACE_MS)); }
                    #[cfg(not(unix))]
                    { break; }
                }
                _ = &mut deadline, if cfg!(unix) && aborted && !escalated => { #[cfg(unix)] { failure=signal_group(group,Signal::SIGKILL).err(); escalated=true; } }
                sent=&mut send_prompt, if prompt_open => {
                    prompt_open=false;
                    // A child that exits without reading its prompt reports why by its own status.
                    if let Err(error)=sent && error.kind()!=std::io::ErrorKind::BrokenPipe { failure=Some(TransportError::Io(error)); }
                }
                read=stdout.read(&mut out), if out_open => {
                    match read { Ok(0)=>out_open=false, Ok(n)=>for event in parser.push(&out[..n]) { if sender.send(Ok(event)).is_err() { break; } },
                        Err(error)=>{ failure=Some(TransportError::Io(error));out_open=false; } }
                }
                read=stderr.read(&mut err), if err_open => {
                    match read { Ok(0)=>err_open=false, Ok(n)=>{ error_bytes.extend_from_slice(&err[..n]); if error_bytes.len()>65536 { error_bytes.drain(..error_bytes.len()-65536); } },
                        Err(error)=>{ failure=Some(TransportError::Io(error));err_open=false; } }
                }
                result=child.wait(), if status.is_none() => { match result { Ok(value)=>status=Some(value),Err(error)=>{ failure=Some(TransportError::Io(error));break; } } }
            }
            if status.is_some() && !out_open && !err_open {
                break;
            }
        }
        // An abort on a target without process groups must still stop the child: kill it and reap it,
        // otherwise cursor-agent keeps running after the caller gave up on it.
        #[cfg(not(unix))]
        if aborted && status.is_none() {
            match child.start_kill() {
                Ok(()) => match child.wait().await {
                    Ok(value) => status = Some(value),
                    Err(error) => {
                        failure.get_or_insert(TransportError::Io(error));
                    }
                },
                Err(error) => {
                    failure.get_or_insert(TransportError::Io(error));
                }
            }
        }
        if let Some(error) = failure {
            drop(done.send(Err(error)));
        } else if aborted {
            if sender
                .send(Ok(json!({"type":"aborted","kind":"aborted"})))
                .is_err()
            {
                drop(sender);
            }
            drop(done.send(Ok(TransportOutcome::Aborted)));
        } else if let Some(status) = status {
            for event in parser.finish() {
                if sender.send(Ok(event)).is_err() {
                    break;
                }
            }
            #[cfg(unix)]
            let signal = {
                use std::os::unix::process::ExitStatusExt;
                status.signal()
            };
            #[cfg(not(unix))]
            let signal = None;
            drop(done.send(Ok(TransportOutcome::Completed {
                exit_code: status.code(),
                signal,
                stderr: String::from_utf8_lossy(&error_bytes).into_owned(),
            })));
        }
    });
    Ok(TransportHandle {
        pid,
        events,
        completed,
        abort,
    })
}
