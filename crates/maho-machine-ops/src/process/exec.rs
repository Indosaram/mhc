//! Port of `packages/machine-ops/src/process/exec.ts`.

use crate::errors::{MachineOpError, OpErrorCode};
use crate::process::oom_score::prefer_exec_child_as_oom_victim;
use crate::process::scopes::{RUNTIME_ENV, SCOPE_ENV, ScopeRegistry, new_scope_token};
use crate::process::wait_child::{StdioStream, WaitForChildProcessOptions, wait_child_with_stdio};
use crate::types::{
    AbortSignal, CommandTransport, EnvMode, ExecRequest, ExecResult, ExecShell, ExecStream,
    OpContext,
};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::AsyncWriteExt;
use tokio::process::Child;

pub type KillTreeFn = Arc<dyn Fn(u32) + Send + Sync>;

/// Variables the machine path passes through to a child; everything else is dropped.
const CURATED_ENV_KEYS: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TERM",
    "TMPDIR",
    "TZ",
    "SystemRoot",
    "SYSTEMROOT",
    "ComSpec",
    "PATHEXT",
    "WINDIR",
    "TEMP",
    "TMP",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "ProgramData",
    "ProgramFiles",
];

pub fn curated_env() -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    for &key in CURATED_ENV_KEYS {
        if let Ok(value) = std::env::var(key) {
            env.insert(key.to_owned(), value);
        }
    }
    env
}

pub fn curated_env_from(source: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    for &key in CURATED_ENV_KEYS {
        if let Some(value) = source.get(key) {
            env.insert(key.to_owned(), value.clone());
        }
    }
    env
}

pub fn default_shell() -> ExecShell {
    if cfg!(windows) {
        let path = std::env::var("ComSpec").unwrap_or_else(|_| "cmd.exe".to_owned());
        ExecShell {
            path,
            args: vec!["/d".to_owned(), "/s".to_owned(), "/c".to_owned()],
            command_transport: CommandTransport::Argv,
        }
    } else {
        ExecShell {
            path: "/bin/sh".to_owned(),
            args: vec!["-c".to_owned()],
            command_transport: CommandTransport::Argv,
        }
    }
}

struct CappedBuffer {
    bytes: Vec<u8>,
    cap: usize,
    truncated: bool,
}

impl CappedBuffer {
    fn new(cap: usize) -> Self {
        Self {
            bytes: Vec::new(),
            cap,
            truncated: false,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        let room = self.cap.saturating_sub(self.bytes.len());
        if room == 0 {
            if !chunk.is_empty() {
                self.truncated = true;
            }
            return;
        }
        let take = chunk.len().min(room);
        if take < chunk.len() {
            self.truncated = true;
        }
        self.bytes.extend_from_slice(&chunk[..take]);
    }
}

/// POSIX: SIGKILL the group, falling back to the leader; Windows: terminate the process.
pub fn default_kill_tree(pid: u32) {
    #[cfg(unix)]
    {
        use nix::sys::signal::{Signal, kill, killpg};
        use nix::unistd::Pid;
        let raw = i32::try_from(pid).unwrap_or(i32::MAX);
        if killpg(Pid::from_raw(raw), Signal::SIGKILL).is_err() {
            let _ = kill(Pid::from_raw(raw), Signal::SIGKILL);
        }
    }
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("taskkill")
            .args(["/pid", &pid.to_string(), "/t", "/f"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Owns everything `run_exec` must tear down when its future is cancelled: the child, its process
/// group and the scope token. The timeout and abort signal are driven inside `run_exec`'s own
/// future, so dropping the call kills the group and reaps the child instead of leaving a watcher
/// behind that would later signal a bare, possibly reused, pid.
struct ExecSupervisor {
    child: Option<Child>,
    kill: Arc<dyn Fn() + Send + Sync>,
    scope_file: Option<PathBuf>,
}

impl ExecSupervisor {
    /// Hands the child to the normal path and disarms [`Drop`].
    fn take_child(&mut self) -> Option<Child> {
        self.scope_file = None;
        self.child.take()
    }
}

impl Drop for ExecSupervisor {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            (self.kill)();
            let _ = child.start_kill();
            // `wait` is async and `drop` cannot block: reap off this task, so the group kill above
            // cannot leave a zombie. The task holds the `Child` itself, never a bare pid.
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = child.wait().await;
                });
            }
        }
        if let Some(scope_file) = self.scope_file.take() {
            // The token file must not outlive the call. The registry's leader entry for the token is
            // pruned by the next `release`/`sweep`, both of which compare recorded start times
            // before signalling, so a stale entry can never reach a reused pid.
            let _ = std::fs::remove_file(scope_file);
        }
    }
}

/// Waits for the pinned sleep, or forever when the call has no timeout.
async fn armed_sleep(sleep: &mut Option<Pin<Box<tokio::time::Sleep>>>) {
    match sleep {
        Some(sleep) => sleep.as_mut().await,
        None => std::future::pending().await,
    }
}

/// Run one command in its own process group (with a scope token when a registry is configured),
/// capped capture, a timeout and abort.
pub async fn run_exec(
    req: ExecRequest,
    ctx: &OpContext,
    scopes: Option<&ScopeRegistry>,
    kill_tree: &KillTreeFn,
) -> Result<ExecResult, MachineOpError> {
    let effective_timeout_ms = match req.timeout_ms {
        Some(Some(ms)) => Some(ms),
        Some(None) => None,
        None => ctx.limits.exec_timeout_default_ms,
    };
    if let Some(0) = effective_timeout_ms {
        return Err(MachineOpError::new(
            OpErrorCode::InvalidArgument,
            "timeoutMs must be positive",
        ));
    }
    let shell = req.shell.clone().unwrap_or_else(default_shell);
    let token = if let Some(scopes) = scopes {
        let tok = new_scope_token();
        let preview: String = req.command.chars().take(64).collect();
        scopes.record(&tok, &ctx.principal.id, &preview).await?;
        Some(tok)
    } else {
        None
    };

    let mut env = match req.env_mode {
        EnvMode::Exact => BTreeMap::new(),
        EnvMode::Overlay => curated_env(),
    };
    if let Some(overrides) = &req.env {
        for (k, v) in overrides {
            env.insert(k.clone(), v.clone());
        }
    }
    if let Some(tok) = &token {
        env.insert(SCOPE_ENV.to_owned(), tok.clone());
        env.remove(RUNTIME_ENV);
    }

    let via_stdin = matches!(shell.command_transport, CommandTransport::Stdin);
    let started_at_ms = now_ms();
    let started = Instant::now();

    let mut cmd = tokio::process::Command::new(&shell.path);
    cmd.args(&shell.args);
    if !via_stdin {
        cmd.arg(&req.command);
    }
    if let Some(cwd) = &req.cwd {
        cmd.current_dir(cwd);
    }
    cmd.env_clear();
    cmd.envs(req.non_utf8_env.iter().map(|(name, value)| (name, value)));
    if token.is_some() {
        cmd.env_remove(RUNTIME_ENV);
    }
    cmd.envs(&env);
    cmd.stdin(if via_stdin {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    #[cfg(unix)]
    cmd.process_group(0);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            if let (Some(scopes), Some(tok)) = (scopes, token.as_deref()) {
                scopes.release(tok).await;
            }
            return Err(MachineOpError::from_io(
                &err,
                Some("spawn"),
                Some(std::path::Path::new(&shell.path)),
            ));
        }
    };

    if via_stdin && let Some(mut stdin) = child.stdin.take() {
        let cmd_bytes = req.command.as_bytes().to_vec();
        tokio::spawn(async move {
            let _ = stdin.write_all(&cmd_bytes).await;
            let _ = stdin.shutdown().await;
        });
    }

    let pid = child.id();
    if let Some(pid) = pid {
        prefer_exec_child_as_oom_victim(pid);
        if let (Some(scopes), Some(tok)) = (scopes, token.as_deref()) {
            scopes.attach(tok, pid);
        }
        if let Some(on_spawn) = &req.on_spawn {
            on_spawn(pid);
        }
    }

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let killed_signal = AbortSignal::default();
    let timed_out = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let aborted = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let trigger_kill = {
        let kill_tree = Arc::clone(kill_tree);
        let killed_signal = killed_signal.clone();
        Arc::new(move || {
            if let Some(pid) = pid {
                kill_tree(pid);
            }
            killed_signal.abort();
        })
    };

    // One supervisor owns the child, the process group and the scope token; the timeout and abort
    // signal stay in this future. Cancelling the call therefore tears all of that down here rather
    // than detaching watchers that would later signal a bare pid.
    let mut supervisor = ExecSupervisor {
        child: Some(child),
        kill: {
            let kill_tree = Arc::clone(kill_tree);
            Arc::new(move || {
                if let Some(pid) = pid {
                    kill_tree(pid);
                }
            })
        },
        scope_file: match (scopes, token.as_deref()) {
            (Some(scopes), Some(tok)) => Some(scopes.token_path(tok)),
            _ => None,
        },
    };

    let mut kill_after: Option<Pin<Box<tokio::time::Sleep>>> =
        effective_timeout_ms.map(|ms| Box::pin(tokio::time::sleep(Duration::from_millis(ms))));

    // Timeout and caller cancellation are watched inside this future while the child drains below.
    let aborting = ctx.signal.clone();
    let mut fired_timeout = false;
    let mut fired_abort = ctx.signal.is_aborted();
    if fired_abort {
        aborted.store(true, std::sync::atomic::Ordering::SeqCst);
        trigger_kill();
    }

    let mut stdout_buf = CappedBuffer::new(ctx.limits.exec_stdout_max_bytes);
    let mut stderr_buf = CappedBuffer::new(ctx.limits.exec_stderr_max_bytes);
    let mut callback_error: Option<MachineOpError> = None;

    let mut waiting = Box::pin(wait_child_with_stdio(
        // `Some` from construction until `take_child` below.
        supervisor
            .child
            .as_mut()
            .expect("the supervisor owns the child"),
        stdout_pipe,
        stderr_pipe,
        WaitForChildProcessOptions {
            signal: Some(killed_signal.clone()),
            abort_exit_grace_ms: None,
        },
        |stream, chunk| {
            let exec_stream = match stream {
                StdioStream::Stdout => {
                    stdout_buf.push(chunk);
                    ExecStream::Stdout
                }
                StdioStream::Stderr => {
                    stderr_buf.push(chunk);
                    ExecStream::Stderr
                }
            };
            if let Some(on_output) = &req.on_output
                && callback_error.is_none()
                && let Err(err) = on_output(chunk, exec_stream)
            {
                callback_error = Some(err);
                trigger_kill();
            }
        },
    ));

    let waited_res = loop {
        tokio::select! {
            // Completion is polled first: a child that already exited must never be "killed" by a
            // timer that became ready in the same poll, since its process group may be reused.
            biased;

            result = &mut waiting => break result,
            () = armed_sleep(&mut kill_after), if !fired_timeout => {
                fired_timeout = true;
                timed_out.store(true, std::sync::atomic::Ordering::SeqCst);
                trigger_kill();
            }
            () = aborting.cancelled(), if !fired_abort => {
                fired_abort = true;
                aborted.store(true, std::sync::atomic::Ordering::SeqCst);
                trigger_kill();
            }
        }
    };
    drop(waiting);

    let mut child = supervisor.take_child();
    let exited = child
        .as_mut()
        .is_some_and(|child| matches!(child.try_wait(), Ok(Some(_))))
        || waited_res
            .as_ref()
            .is_ok_and(|w| w.exit_code.is_some() || w.signal.is_some());
    if exited {
        if let (Some(pid), Some(on_exit)) = (pid, req.on_exit.clone()) {
            on_exit(pid);
        }
    } else if let (Some(child), Some(on_exit), Some(pid)) = (child, req.on_exit.clone(), pid) {
        // Child survived the kill grace period: fire `on_exit` once it actually exits.
        tokio::spawn(async move {
            let mut child = child;
            let _ = child.wait().await;
            on_exit(pid);
        });
    }

    if let (Some(scopes), Some(tok)) = (scopes, token.as_deref()) {
        scopes.release(tok).await;
    }

    if let Some(err) = callback_error {
        return Err(err);
    }

    let waited = waited_res?;
    Ok(ExecResult {
        pid,
        exit_code: waited.exit_code,
        signal: waited.signal,
        stdout: stdout_buf.bytes,
        stderr: stderr_buf.bytes,
        stdout_truncated: stdout_buf.truncated,
        stderr_truncated: stderr_buf.truncated,
        timed_out: timed_out.load(std::sync::atomic::Ordering::SeqCst),
        aborted: aborted.load(std::sync::atomic::Ordering::SeqCst),
        started_at_ms,
        duration_ms: started.elapsed().as_millis() as u64,
        scope_token: token,
    })
}
