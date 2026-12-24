use maho_ext_api::{ExecOptions, ExecResult};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::io::AsyncReadExt;

/// Quiet grace after the direct child exits before abandoned inherited pipes are dropped.
const IDLE_GRACE: Duration = Duration::from_millis(250);
/// Time between SIGTERM and SIGKILL of the whole group, and the bound on the final drain.
const TERMINATE_GRACE: Duration = Duration::from_secs(1);

pub async fn exec_command(
    command: &str,
    args: &[String],
    cwd: &Path,
    options: ExecOptions,
) -> ExecResult {
    let mut command = tokio::process::Command::new(command);
    command
        .args(args)
        .current_dir(options.cwd.as_deref().unwrap_or(cwd))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_remove("__PI_INTERNAL_SPAWN")
        .kill_on_drop(true);
    // Its own group, so a timeout reaches the descendants that inherited its stdio, not just the
    // direct child.
    #[cfg(unix)]
    command.process_group(0);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return ExecResult {
                stdout: String::new(),
                stderr: error.to_string(),
                code: 1,
                killed: false,
            };
        }
    };
    // Read once: `child.id()` is `None` after the leader is reaped, while the group must stay
    // addressable as long as a descendant holds the inherited pipes.
    let group = child.id();
    let pre_aborted = options
        .signal
        .as_ref()
        .is_some_and(|signal| signal.is_aborted());
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut out_buffer = [0; 8192];
    let mut err_buffer = [0; 8192];
    let mut status = None;
    let mut killed = pre_aborted;
    // Set once the direct child exited: the remaining drain of inherited pipes gets one fixed
    // allowance that reads may not extend, so a surviving descendant cannot keep the call alive.
    let mut exit_drain_deadline = None;
    // Set once the call is being terminated. It bounds the drain independently of the child's
    // status, so reads below cannot extend the call the way the idle grace can.
    let mut terminate_deadline = None;
    let timeout = options
        .timeout_ms
        .filter(|ms| *ms > 0)
        .map(|ms| tokio::time::Instant::now() + Duration::from_millis(ms));
    if pre_aborted {
        terminate(&mut child, group).await;
        terminate_deadline = Some(tokio::time::Instant::now() + TERMINATE_GRACE);
    }
    loop {
        if status.is_some() && stdout.is_none() && stderr.is_none() {
            break;
        }
        tokio::select! {
            result = child.wait(), if status.is_none() => {
                status = Some(result.map(|status| status.code().unwrap_or(0)).unwrap_or(1));
                exit_drain_deadline = Some(tokio::time::Instant::now() + IDLE_GRACE);
            }
            result = async { stdout.as_mut().expect("open stdout").read(&mut out_buffer).await }, if stdout.is_some() => {
                match result {
                    Ok(0) | Err(_) => stdout = None,
                    Ok(count) => {
                        out.extend_from_slice(&out_buffer[..count]);
                    }
                }
            }
            result = async { stderr.as_mut().expect("open stderr").read(&mut err_buffer).await }, if stderr.is_some() => {
                match result {
                    Ok(0) | Err(_) => stderr = None,
                    Ok(count) => {
                        err.extend_from_slice(&err_buffer[..count]);
                    }
                }
            }
            () = async { options.signal.as_ref().expect("abort signal").cancelled().await }, if options.signal.is_some() && !killed => {
                killed = true;
                terminate(&mut child, group).await;
                terminate_deadline = Some(tokio::time::Instant::now() + TERMINATE_GRACE);
            }
            () = deadline(timeout), if timeout.is_some() && !killed => {
                killed = true;
                terminate(&mut child, group).await;
                terminate_deadline = Some(tokio::time::Instant::now() + TERMINATE_GRACE);
            }
            () = deadline(terminate_deadline), if terminate_deadline.is_some() => {
                // Hard end: kill what is left of the group and start no new read, so descendants
                // that keep writing to the inherited pipes are cut off here whatever their state.
                kill_group(&mut child, group);
                if status.is_none() {
                    status = Some(
                        child
                            .wait()
                            .await
                            .map(|status| status.code().unwrap_or(0))
                            .unwrap_or(1),
                    );
                }
                break;
            }
            () = deadline(exit_drain_deadline), if exit_drain_deadline.is_some() && terminate_deadline.is_none() => {
                // The direct child is gone but something it spawned still holds the pipes. Reads no
                // longer extend this deadline, so stop draining here rather than for as long as that
                // descendant keeps writing. It is left alone: a background process the child started
                // outlives the call, and ending the drain is not a kill.
                break;
            }
        }
    }
    ExecResult {
        stdout: String::from_utf8_lossy(&out).into_owned(),
        stderr: String::from_utf8_lossy(&err).into_owned(),
        code: status.unwrap_or(0),
        killed,
    }
}

async fn deadline(deadline: Option<tokio::time::Instant>) {
    tokio::time::sleep_until(deadline.expect("enabled deadline")).await;
}

/// SIGTERM the child's whole group, so descendants that inherited its stdio stop writing too.
#[cfg(unix)]
async fn terminate(_child: &mut tokio::process::Child, group: Option<u32>) {
    signal_group(group, nix::sys::signal::Signal::SIGTERM);
}

/// Ends the child and its descendants. The tree is found through the child, so that goes first.
#[cfg(not(unix))]
async fn terminate(child: &mut tokio::process::Child, _group: Option<u32>) {
    // The id is there only until the child is reaped, so it cannot name another process.
    if let Some(pid) = child.id().and_then(|pid| i32::try_from(pid).ok()) {
        // A failed task leaves the direct child, which is ended below either way.
        let _ =
            tokio::task::spawn_blocking(move || maho_tools::shell::kill_process_tree(pid)).await;
    }
    let _ = child.start_kill();
}

/// SIGKILL whatever is left of the group once the termination grace has passed.
#[cfg(unix)]
fn kill_group(child: &mut tokio::process::Child, group: Option<u32>) {
    signal_group(group, nix::sys::signal::Signal::SIGKILL);
    let _ = child.start_kill();
}

#[cfg(not(unix))]
fn kill_group(child: &mut tokio::process::Child, _group: Option<u32>) {
    let _ = child.start_kill();
}

/// Signals the process group led by `group` (spawned with `process_group(0)`).
#[cfg(unix)]
fn signal_group(group: Option<u32>, signal: nix::sys::signal::Signal) {
    if let Some(raw) = group.and_then(|id| i32::try_from(id).ok()) {
        let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(-raw), signal);
    }
}
