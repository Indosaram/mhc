use crate::{definition::AbortSignal, grep::engine::GrepEngineError};
use std::{path::Path, time::Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

async fn bounded_output(
    mut pipe: impl AsyncRead + Unpin,
    limit: usize,
    listing: bool,
) -> Result<Vec<u8>, GrepEngineError> {
    let mut bytes = Vec::new();
    let mut paths = 0;
    let mut chunk = [0; 8192];
    loop {
        let n = pipe
            .read(&mut chunk)
            .await
            .map_err(|e| GrepEngineError::EngineUnavailable(e.to_string()))?;
        if n == 0 {
            return Ok(bytes);
        }
        if listing {
            paths += chunk[..n].iter().filter(|&&b| b == 0).count();
        }
        if n > limit - bytes.len() || paths > 65536 {
            return Err(GrepEngineError::EngineUnavailable(
                "ripgrep output resource limit exceeded".into(),
            ));
        }
        bytes.extend_from_slice(&chunk[..n]);
    }
}
pub fn check(deadline: Instant, signal: &AbortSignal) -> Result<(), GrepEngineError> {
    if signal.is_aborted() {
        return Err(GrepEngineError::Aborted);
    }
    if Instant::now() >= deadline {
        return Err(GrepEngineError::EngineUnavailable("TIMED_OUT".into()));
    }
    Ok(())
}
pub async fn run(
    args: &[String],
    cwd: &Path,
    input: Option<Vec<u8>>,
    deadline: Instant,
    signal: &AbortSignal,
) -> Result<Vec<u8>, GrepEngineError> {
    if signal.is_aborted() {
        return Err(GrepEngineError::Aborted);
    }
    if Instant::now() >= deadline {
        return Err(GrepEngineError::EngineUnavailable("TIMED_OUT".into()));
    }
    if let Some(overflow) = super::argv::command_line_overflow(args, super::argv::platform()) {
        return Err(GrepEngineError::EngineUnavailable(format!(
            "Cannot run ripgrep: {overflow}. Search fewer paths at once."
        )));
    }
    let executable = crate::managed_tools::ensure_tool(crate::managed_tools::ManagedTool::Rg)
        .await
        .ok_or_else(|| {
            GrepEngineError::EngineUnavailable(
                "ripgrep is unavailable and could not be downloaded".into(),
            )
        })?;
    if signal.is_aborted() {
        return Err(GrepEngineError::Aborted);
    }
    if Instant::now() >= deadline {
        return Err(GrepEngineError::EngineUnavailable("TIMED_OUT".into()));
    }
    let mut command = tokio::process::Command::new(executable);
    command
        .args(args)
        .current_dir(cwd)
        .kill_on_drop(true)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|e| GrepEngineError::EngineUnavailable(format!("Failed to run ripgrep: {e}")))?;
    let stdin = child.stdin.take();
    let operation = async {
        let writer = async {
            if let (Some(mut stdin), Some(input)) = (stdin, input)
                && let Err(error) = stdin.write_all(&input).await
                && error.kind() != std::io::ErrorKind::BrokenPipe
            {
                return Err(GrepEngineError::EngineUnavailable(format!(
                    "Failed to write ripgrep input: {error}"
                )));
            }
            Ok(())
        };
        let reader = async {
            let stdout = child.stdout.take().expect("piped rg stdout");
            let stderr = child.stderr.take().expect("piped rg stderr");
            let listing = args.first().is_some_and(|arg| arg == "--files");
            let (stdout, stderr) = tokio::try_join!(
                bounded_output(stdout, if listing { 8 << 20 } else { usize::MAX }, listing),
                bounded_output(stderr, 64 << 10, false),
            )?;
            let status = child
                .wait()
                .await
                .map_err(|e| GrepEngineError::EngineUnavailable(e.to_string()))?;
            Ok(std::process::Output {
                status,
                stdout,
                stderr,
            })
        };
        let (_, output) = tokio::try_join!(writer, reader)?;
        let error = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if !(matches!(output.status.code(), Some(0 | 1))
            || output.status.code() == Some(2)
                && error.lines().all(|line| {
                    line.starts_with("No files were searched")
                        || line == "Running with --debug will show why files are being skipped."
                }))
        {
            let lower = error.to_lowercase();
            return Err(
                if lower.contains("look-around") || lower.contains("backreference") {
                    GrepEngineError::UnsupportedRegex(error)
                } else if lower.contains("regex parse error")
                    || lower.contains("error compiling pattern")
                    || lower.contains("not allowed in a regex")
                {
                    GrepEngineError::InvalidPattern(error)
                } else if lower.contains("error parsing glob") {
                    GrepEngineError::InvalidGlob(error)
                } else if lower.contains("file type") {
                    GrepEngineError::UnknownType(error)
                } else {
                    GrepEngineError::EngineUnavailable(error)
                },
            );
        }
        Ok(output.stdout)
    };
    tokio::select! {
        result = operation => result,
        () = signal.cancelled() => Err(GrepEngineError::Aborted),
        () = tokio::time::sleep_until(deadline.into()) => Err(GrepEngineError::EngineUnavailable("TIMED_OUT".into())),
    }
}
