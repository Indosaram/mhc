use crate::{
    config_schema::{McpServerConfig, Transport},
    errors::{McpError, McpErrorKind},
    log::{McpLogger, redact_mcp_log_text},
};
use maho_support::process_probe::KnownProcess;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{io::AsyncReadExt, process::Child};
pub const MCP_STDIO_DIAGNOSTIC_TIMEOUT_MS: u64 = 5000;
const MAX_BYTES: usize = 2048;
fn meaningful_lines(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| redact_mcp_log_text(line).unwrap_or_else(|_| "<redaction failed>".into()))
        .collect()
}
fn bound(lines: &[String]) -> String {
    let mut output = String::new();
    for line in lines {
        let next = if output.is_empty() {
            line.clone()
        } else {
            format!("{output}\n{line}")
        };
        if next.len() > MAX_BYTES {
            break;
        }
        output = next;
    }
    if output.is_empty() {
        lines
            .first()
            .map_or_else(String::new, |line| line.chars().take(MAX_BYTES).collect())
    } else {
        output
    }
}
fn captured(logger: &McpLogger) -> Vec<String> {
    meaningful_lines(
        &logger
            .get_ring_buffer()
            .iter()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|line| line.get("channel").and_then(Value::as_str) == Some("stderr"))
            .filter_map(|line| {
                line.get("message")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .collect::<Vec<_>>()
            .join("\n"),
    )
}
fn connect_error(server: &str, cause: &McpError, diagnostic: Option<String>) -> McpError {
    let mut message = format!(
        "MCP server {server} failed during connect: {}",
        cause.message
    );
    if let Some(diagnostic) = diagnostic.filter(|text| !text.is_empty()) {
        message.push('\n');
        message.push_str(&diagnostic);
    }
    let mut error = McpError::new(
        McpErrorKind::Connect,
        maho_core::config_reference_redaction::redact_resolved_reference_values(
            &message,
            "<redacted>",
        ),
    );
    error.server_name = Some(server.into());
    error.phase = Some("connect".into());
    error.retriable = true;
    error.cause = Some(Box::new(
        json!({"message":cause.message,"cause":cause.cause}),
    ));
    error
}
pub fn diagnose_captured_mcp_connect_failure(
    server: &str,
    config: &McpServerConfig,
    cause: &McpError,
    logger: &McpLogger,
) -> Option<McpError> {
    if config.transport != Some(Transport::Stdio) {
        return None;
    }
    let lines = captured(logger);
    if lines.is_empty() {
        None
    } else {
        Some(connect_error(server, cause, Some(bound(&lines))))
    }
}
/// What the rerun printed, or that it timed out; a rerun that does not end by itself is killed.
async fn diagnostic_output(mut child: Child) -> Option<String> {
    let mut stdout = child.stdout.take().expect("piped diagnostic stdout");
    let mut stderr = child.stderr.take().expect("piped diagnostic stderr");
    let mut out = Vec::new();
    let mut err = Vec::new();
    let run = async {
        let mut stdout_open = true;
        let mut stderr_open = true;
        let mut out_chunk = [0; 1024];
        let mut err_chunk = [0; 1024];
        while stdout_open || stderr_open {
            tokio::select! {
                read=stdout.read(&mut out_chunk),if stdout_open=>{let read=read?;stdout_open=read!=0;out.extend_from_slice(&out_chunk[..read]);},
                read=stderr.read(&mut err_chunk),if stderr_open=>{let read=read?;stderr_open=read!=0;err.extend_from_slice(&err_chunk[..read]);},
            }
            if out.len() > MAX_BYTES * 4 || err.len() > MAX_BYTES * 4 {
                return Ok(false);
            }
        }
        child.wait().await?;
        Ok::<_, std::io::Error>(true)
    };
    let exited =
        tokio::time::timeout(Duration::from_millis(MCP_STDIO_DIAGNOSTIC_TIMEOUT_MS), run).await;
    if !matches!(exited, Ok(Ok(true))) {
        kill_tree(&mut child).await;
    }
    match exited {
        Err(_) => Some(format!(
            "diagnostic rerun timed out after {MCP_STDIO_DIAGNOSTIC_TIMEOUT_MS}ms"
        )),
        Ok(Err(_)) => None,
        Ok(Ok(_)) => {
            let lines = meaningful_lines(&format!(
                "{}\n{}",
                String::from_utf8_lossy(&err),
                String::from_utf8_lossy(&out)
            ));
            if lines.is_empty() {
                None
            } else {
                Some(bound(&lines))
            }
        }
    }
}
/// Kills `child` and its descendants: behind a wrapper such as npx.cmd the server is a grandchild,
/// out of the reach of `Child::kill` and `kill_on_drop`.
async fn kill_tree(child: &mut Child) {
    let Some(root) = child.id().and_then(KnownProcess::find) else {
        return;
    };
    let wait = Duration::from_millis(200);
    // On Unix a killed root counts as alive until it is waited for, so both run together. The bound
    // covers a root the reap refuses to kill.
    let _ = tokio::join!(
        crate::process_tree::reap_process_tree(&root, wait, wait),
        tokio::time::timeout(Duration::from_secs(1), child.wait()),
    );
}
pub async fn diagnose_mcp_connect_failure(
    server: &str,
    config: &McpServerConfig,
    env: Option<&BTreeMap<String, String>>,
    cause: &McpError,
    logger: Arc<Mutex<McpLogger>>,
) -> McpError {
    // maybeDiagnoseStdioFailure returns null for non-stdio servers; the cause is still wrapped and redacted.
    if config.transport != Some(Transport::Stdio) {
        return connect_error(server, cause, None);
    }
    let lines = captured(
        &logger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    if !lines.is_empty() {
        return connect_error(server, cause, Some(bound(&lines)));
    }
    let Some(command) = config
        .command
        .as_ref()
        .filter(|command| !command.trim().is_empty())
    else {
        return connect_error(server, cause, None);
    };
    let merged = crate::stdio_env::spawn_env(
        &crate::stdio_env::server_env(env, config.env.as_ref(), cfg!(windows)),
        true,
    );
    let spawned = crate::transport_sdk::stdio_command(
        command,
        config.args.as_deref().unwrap_or(&[]),
        config.cwd.as_deref(),
        &merged,
    )
    .stdin(Stdio::null())
    .spawn();
    let diagnostic = match spawned {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let cwd = config.cwd.clone().unwrap_or_else(|| {
                std::env::current_dir()
                    .map_or_else(|_| String::new(), |path| path.display().to_string())
            });
            Some(meaningful_lines(&format!("command not found: {command}\ncwd: {cwd}\nPATH: {}\nInstall the command, add it to PATH, or configure an absolute command path in mcp.json.",merged.get("PATH").map_or_else(Default::default,|path|path.to_string_lossy()))).join("\n"))
        }
        Err(_) => None,
        Ok(child) => diagnostic_output(child).await,
    };
    connect_error(server, cause, diagnostic)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn non_stdio_failures_are_wrapped_and_redact_resolved_reference_values() {
        maho_core::config_reference_redaction::remember_resolved_reference_value(
            "diagnose-resolved-secret-value",
        );
        let root = tempfile::tempdir().unwrap();
        let logger = Arc::new(Mutex::new(
            McpLogger::new("remote", root.path(), None).unwrap(),
        ));
        let config = McpServerConfig {
            transport: Some(Transport::Http),
            url: Some("https://example.test/mcp".into()),
            ..Default::default()
        };
        let cause = McpError::new(
            McpErrorKind::Connect,
            "rejected diagnose-resolved-secret-value",
        );
        let error = diagnose_mcp_connect_failure("remote", &config, None, &cause, logger).await;
        assert_eq!(
            error.message,
            "MCP server remote failed during connect: rejected <redacted>"
        );
        assert_eq!(error.phase.as_deref(), Some("connect"));
        assert!(error.retriable);
        assert_eq!(error.server_name.as_deref(), Some("remote"));
    }
}
