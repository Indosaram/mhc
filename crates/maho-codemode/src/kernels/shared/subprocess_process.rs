use crate::bridge::protocol::{decode_bridge_frame, encode_bridge_frame};
use serde_json::Value;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Child;
use tokio::sync::mpsc;

/// Largest protocol line accepted from a worker process. A longer line is a
/// protocol violation, not output, so it is reported instead of buffered.
const MAX_FRAME_LINE_BYTES: usize = 64 * 1024 * 1024;

/// How long already-buffered worker output may still be read after the worker
/// process itself exited.
const DRAIN_AFTER_EXIT: Duration = Duration::from_millis(250);

/// Reads one `\n`-terminated line into `line` without ever buffering more than
/// [`MAX_FRAME_LINE_BYTES`]. Returns `Ok(None)` at EOF, and `Err(true)` when the
/// line exceeded the cap.
async fn read_bounded_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    line: &mut Vec<u8>,
) -> Result<Option<()>, bool> {
    line.clear();
    loop {
        let available = match reader.fill_buf().await {
            Ok(available) => available,
            Err(_) => return Ok(None),
        };
        if available.is_empty() {
            return if line.is_empty() {
                Ok(None)
            } else {
                Ok(Some(()))
            };
        }
        match available.iter().position(|byte| *byte == b'\n') {
            Some(index) => {
                if line.len() + index > MAX_FRAME_LINE_BYTES {
                    return Err(true);
                }
                line.extend_from_slice(&available[..index]);
                reader.consume(index + 1);
                return Ok(Some(()));
            }
            None => {
                let length = available.len();
                if line.len() + length > MAX_FRAME_LINE_BYTES {
                    return Err(true);
                }
                line.extend_from_slice(available);
                reader.consume(length);
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ProcessError {
    #[error("Kernel process error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Kernel process did not exit after SIGKILL")]
    Retirement,
    #[error("Kernel is closed")]
    Closed,
    #[error("Kernel startup failed: {0}")]
    Startup(String),
    #[error("Kernel exited before completing the cell")]
    Exited,
    #[error("JavaScript worker exited: {0}")]
    ExitedWithStatus(std::process::ExitStatus),
    #[error("{message}")]
    WorkerFailure {
        message: String,
        name: Option<String>,
        stack: Option<String>,
    },
    #[error("Kernel frame serialization failed: {0}")]
    Json(#[from] serde_json::Error),
}

pub struct SubprocessProcess {
    child: Child,
    /// Captured at spawn: `Child::id` goes `None` once the child is reaped, and the group
    /// survives a crash.
    group_pid: Option<u32>,
    input: mpsc::UnboundedSender<String>,
    output: mpsc::Receiver<Result<Value, ProcessError>>,
    crash_cause: std::sync::Arc<std::sync::Mutex<Option<Value>>>,
    readers: Vec<tokio::task::JoinHandle<()>>,
    retiring: bool,
}

impl SubprocessProcess {
    pub fn spawn(
        command: impl AsRef<std::ffi::OsStr>,
        args: &[String],
        cwd: &Path,
        env: &std::collections::HashMap<String, String>,
        non_utf8_env: &[(String, std::ffi::OsString)],
    ) -> Result<Self, ProcessError> {
        Self::spawn_with_frame_token(command, args, cwd, env, non_utf8_env, None)
    }
    pub fn spawn_with_frame_token(
        command: impl AsRef<std::ffi::OsStr>,
        args: &[String],
        cwd: &Path,
        env: &std::collections::HashMap<String, String>,
        non_utf8_env: &[(String, std::ffi::OsString)],
        token: Option<String>,
    ) -> Result<Self, ProcessError> {
        let mut command = tokio::process::Command::new(command);
        command
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .envs(non_utf8_env.iter().map(|(name, value)| (name, value)))
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000);
        let mut child = command.spawn()?;
        let group_pid = child.id();
        let mut input = child
            .stdin
            .take()
            .ok_or_else(|| ProcessError::Startup("stdin unavailable".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ProcessError::Startup("stdout unavailable".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| ProcessError::Startup("stderr unavailable".into()))?;
        let (sender, output) = mpsc::channel(256);
        let error_sender = sender.clone();
        let write_errors = sender.downgrade();
        // Match child.stdin.write: enqueue in order without waiting for pipe capacity.
        let (input_sender, mut writes) = mpsc::unbounded_channel::<String>();
        let writer_task = tokio::spawn(async move {
            while let Some(frame) = writes.recv().await {
                if let Err(error) = input.write_all(frame.as_bytes()).await {
                    if let Some(sender) = write_errors.upgrade() {
                        let _ = sender.send(Err(ProcessError::Io(error))).await;
                    }
                    return;
                }
            }
        });
        let crash_cause = std::sync::Arc::new(std::sync::Mutex::new(None));
        let stderr_crash_cause = crash_cause.clone();
        let stderr_token = token.clone();
        // A newline-free stream would otherwise accumulate an unbounded `String` in
        // `lines()`, so read with an explicit per-line cap and report an oversized
        // frame instead of exhausting host memory.
        let stdout_task = tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut line = Vec::new();
            loop {
                match read_bounded_line(&mut reader, &mut line).await {
                    Ok(Some(())) => {
                        let text = String::from_utf8_lossy(&line).into_owned();
                        let message = match &token {
                            Some(token) => super::super::js::process_worker::decode_process_frame(&text, token),
                            None => decode_bridge_frame(&text, None).unwrap_or_else(|error| serde_json::json!({"type":"text","stream":"stderr","data":format!("{error}\n")})),
                        };
                        if sender.send(Ok(message)).await.is_err() {
                            return;
                        }
                    }
                    Ok(None) => return,
                    Err(oversized) => {
                        let message =
                            format!("kernel frame exceeded the {MAX_FRAME_LINE_BYTES}-byte limit");
                        let _ = sender
                            .send(Ok(serde_json::json!({
                                "type": "init-failed",
                                "error": {"message": message},
                            })))
                            .await;
                        if oversized {
                            maho_ext_api::diagnostic(&message);
                        }
                        return;
                    }
                }
            }
        });
        let stderr_task = tokio::spawn(async move {
            let mut stderr = stderr;
            let mut chunk = [0u8; 8192];
            let mut tail = Vec::new();
            loop {
                match stderr.read(&mut chunk).await {
                    Ok(0) => return,
                    Ok(length) => {
                        if let Some(token) = &stderr_token {
                            tail.extend_from_slice(&chunk[..length]);
                            if tail.len() > 16 * 1024 {
                                tail.drain(..tail.len() - 16 * 1024);
                            }
                            if let Some(cause) = super::super::js::process_worker::crash_cause_from(
                                &String::from_utf8_lossy(&tail),
                                token,
                            ) {
                                *stderr_crash_cause.lock().expect("JS crash cause lock") =
                                    Some(cause);
                            }
                        }
                        if error_sender.send(Ok(serde_json::json!({"type":"text","stream":"stderr","data":String::from_utf8_lossy(&chunk[..length])}))).await.is_err() { return; }
                    }
                    Err(error) => {
                        maho_ext_api::diagnostic(&format!("kernel stderr read failed: {error}"));
                        return;
                    }
                }
            }
        });
        Ok(Self {
            child,
            group_pid,
            input: input_sender,
            output,
            crash_cause,
            readers: vec![stdout_task, stderr_task, writer_task],
            retiring: false,
        })
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }
    /// The process-group leader id, retained after reaping so descendants can still be killed.
    pub fn group_pid(&self) -> Option<u32> {
        self.group_pid
    }
    pub async fn send_token(&mut self, token: &str) -> Result<(), ProcessError> {
        self.input
            .send(format!("{token}\n"))
            .map_err(|_| ProcessError::Closed)?;
        Ok(())
    }
    pub async fn wait(&mut self) -> Result<std::process::ExitStatus, ProcessError> {
        self.child.wait().await.map_err(ProcessError::Io)
    }
    pub async fn try_wait(&mut self) -> Result<Option<std::process::ExitStatus>, ProcessError> {
        self.child.try_wait().map_err(ProcessError::Io)
    }
    pub fn is_retiring(&self) -> bool {
        self.retiring
    }
    pub async fn send(&mut self, message: &Value) -> Result<bool, ProcessError> {
        if self.retiring {
            return Ok(false);
        }
        self.input
            .send(encode_bridge_frame(message)?)
            .map_err(|_| ProcessError::Closed)?;
        Ok(true)
    }
    pub async fn next_message(&mut self) -> Result<Value, ProcessError> {
        if self.retiring {
            return Err(ProcessError::Exited);
        }
        // A descendant can hold the worker's stdout open after the worker itself
        // exits, so pipe EOF alone must not decide the cell's fate. Race the pipe
        // against the worker's own exit and give buffered output a bounded drain.
        let message = {
            let Self { child, output, .. } = self;
            tokio::select! {
                message = output.recv() => message,
                _status = child.wait() => {
                    tokio::time::timeout(DRAIN_AFTER_EXIT, output.recv())
                        .await
                        .unwrap_or_default()
                }
            }
        };
        match message {
            Some(message) => message,
            None => {
                let status = self.child.wait().await?;
                let cause = self.crash_cause.lock().expect("JS crash cause lock").take();
                // A crashed kernel still owns its group: reap descendants before reporting the exit.
                self.sweep_group(self.group_pid).await;
                match cause {
                    Some(cause) => Err(super::super::js::worker_host::error_from_bridge(&cause)),
                    None => Err(ProcessError::ExitedWithStatus(status)),
                }
            }
        }
    }
    pub fn retire(&mut self) {
        self.retiring = true;
        for task in &self.readers {
            task.abort();
        }
        #[cfg(unix)]
        if let Some(pid) = self.group_pid
            && let Some(pid) = i32::try_from(pid)
                .ok()
                .and_then(rustix::process::Pid::from_raw)
        {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
    }
    pub async fn terminate(
        &mut self,
        initial_signal: &str,
        escalation: Duration,
    ) -> Result<(), ProcessError> {
        self.retire();
        let pid = self.child.id();
        if self.child.try_wait()?.is_some() {
            self.sweep_group(pid).await;
            self.join_readers().await;
            return Ok(());
        }
        self.signal(initial_signal).await?;
        if let Ok(status) = tokio::time::timeout(escalation, self.child.wait()).await {
            status?;
            self.sweep_group(pid).await;
            self.join_readers().await;
            return Ok(());
        }
        self.signal("KILL").await?;
        tokio::time::timeout(Duration::from_millis(500), self.child.wait())
            .await
            .map_err(|_| ProcessError::Retirement)??;
        self.sweep_group(pid).await;
        self.join_readers().await;
        Ok(())
    }
    async fn join_readers(&mut self) {
        for reader in self.readers.drain(..) {
            let _ = reader.await;
        }
    }
    async fn sweep_group(&self, pid: Option<u32>) {
        #[cfg(unix)]
        if let Some(pid) = pid
            && let Some(pid) = i32::try_from(pid)
                .ok()
                .and_then(rustix::process::Pid::from_raw)
        {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
        #[cfg(not(unix))]
        let _ = pid;
    }
    pub async fn shutdown(&mut self, frame: Option<&Value>) -> Result<(), ProcessError> {
        if let Some(frame) = frame {
            let _ = self.send(frame).await;
        }
        self.terminate("TERM", Duration::from_millis(1500)).await
    }
    async fn signal(&mut self, signal: &str) -> Result<(), ProcessError> {
        #[cfg(not(unix))]
        {
            let _ = signal;
            if let Some(pid) = self.child.id() {
                super::super::js::process_tree_host::terminate_process_trees(
                    &[pid],
                    super::super::js::process_tree_host::TerminateProcessTreesOptions {
                        grace_ms: 0,
                        kill_wait_ms: Some(500),
                        owner_pid: None,
                    },
                )
                .await;
            }
        }
        #[cfg(unix)]
        if let Some(pid) = self.child.id() {
            use rustix::process::Signal;
            let known = match signal {
                "HUP" | "1" => Some(Signal::HUP),
                "INT" | "2" => Some(Signal::INT),
                "QUIT" | "3" => Some(Signal::QUIT),
                "KILL" | "9" => Some(Signal::KILL),
                "TERM" | "15" => Some(Signal::TERM),
                _ => None,
            };
            if let Some(sig) = known {
                let sent = i32::try_from(pid)
                    .ok()
                    .and_then(rustix::process::Pid::from_raw)
                    .is_some_and(|pid| rustix::process::kill_process_group(pid, sig).is_ok());
                if sent {
                    return Ok(());
                }
                self.child.start_kill()?;
                return Ok(());
            }
            let status = tokio::process::Command::new("kill")
                .args([format!("-{signal}"), "--".into(), format!("-{pid}")])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await?;
            if status.success() {
                return Ok(());
            }
        }
        self.child.start_kill()?;
        Ok(())
    }
}

impl Drop for SubprocessProcess {
    fn drop(&mut self) {
        for task in &self.readers {
            task.abort();
        }
        // Dropping a crashed kernel must not leave its descendants alive.
        #[cfg(unix)]
        if let Some(pid) = self.group_pid
            && let Some(pid) = i32::try_from(pid)
                .ok()
                .and_then(rustix::process::Pid::from_raw)
        {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
    }
}
