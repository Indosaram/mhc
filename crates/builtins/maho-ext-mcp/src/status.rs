use crate::{
    connection_types::ServerConnectionState,
    expose::status::McpServerExposureStatus,
    service_types::{McpLifecycleState, McpServerSnapshot},
};
pub struct McpStatusRow {
    pub exposure: McpServerExposureStatus,
    pub snapshot: McpServerSnapshot,
}
pub async fn build_mcp_status_rows<F, Fut>(
    snapshots: Vec<McpServerSnapshot>,
    get_exposure_status: F,
) -> Vec<McpStatusRow>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = McpServerExposureStatus>,
{
    futures::future::join_all(snapshots.into_iter().map(|snapshot| {
        let exposure = get_exposure_status(snapshot.name.clone());
        async move {
            McpStatusRow {
                exposure: exposure.await,
                snapshot,
            }
        }
    }))
    .await
}
/// The line that names a server which failed and is not connected, for a run without `/mcp`. The
/// folder and PATH that a missing command was looked up in are left to `/mcp`.
pub fn format_unavailable_server(snapshot: &McpServerSnapshot) -> Option<String> {
    if snapshot.lifecycle_state == McpLifecycleState::Connection(ServerConnectionState::Connected) {
        return None;
    }
    // The name can come from a project's config and the error may quote the server's own output, so
    // no control character of either is kept.
    let name = snapshot.name.replace(char::is_control, "");
    let error = snapshot
        .last_error
        .as_ref()?
        .replace(&snapshot.name, &name)
        .split(char::is_control)
        .map(str::trim)
        .filter(|part| {
            !part.is_empty() && !part.starts_with("cwd: ") && !part.starts_with("PATH: ")
        })
        .collect::<Vec<_>>()
        .join("; ");
    let subject = format!("MCP server {name} ");
    // The transport and the diagnosis of a failed connect both put this in front.
    let connect = format!("{subject}failed during connect: ");
    let error = match error.strip_prefix(&connect) {
        Some(rest) if rest.starts_with(&connect) => rest,
        _ => &error,
    };
    Some(if error.starts_with(&subject) {
        error.to_owned()
    } else {
        format!("{subject}is not available: {error}")
    })
}
pub fn format_mcp_status(title: &str, rows: &[McpStatusRow]) -> String {
    let mut lines = vec![title.to_owned()];
    for row in rows {
        let snapshot = &row.snapshot;
        let average = if snapshot.counters.call_count == 0 {
            0.0
        } else {
            (snapshot.counters.total_latency_ms / (snapshot.counters.call_count as f64) + 0.5)
                .floor()
        };
        let config = serde_json::to_value(snapshot.config_state).unwrap_or_default();
        let lifecycle = serde_json::to_value(snapshot.lifecycle_state).unwrap_or_default();
        let source = snapshot
            .source
            .map_or_else(|| "n/a".into(), |source| source.to_string());
        let path = snapshot
            .source_path
            .as_ref()
            .map_or_else(|| "n/a".into(), |path| path.display().to_string());
        let tools = row
            .exposure
            .tool_count
            .map_or_else(|| "?".into(), |count| count.to_string());
        let uptime = match snapshot.uptime_ms {
            None => "n/a".into(),
            Some(ms) if ms < 1000.0 => "<1s".into(),
            Some(ms) => format!("{}s", (ms / 1000.0 + 0.5).floor()),
        };
        let mut line = format!(
            "{} {} state={} origin={} source={} tools={} uptime={} calls={} errors={} latency={}ms reconnects={}",
            snapshot.name,
            config.as_str().unwrap_or(""),
            lifecycle.as_str().unwrap_or(""),
            source,
            path,
            tools,
            uptime,
            snapshot.counters.call_count,
            snapshot.counters.error_count,
            average,
            snapshot.counters.reconnect_count
        );
        if let Some(error) = snapshot
            .last_error
            .as_ref()
            .filter(|error| !error.is_empty())
        {
            line.push_str(&format!(" lastError={error}"));
        }
        if let Some(hint) = row.exposure.hint.as_ref().filter(|hint| !hint.is_empty()) {
            line.push_str(&format!(" hint={hint}"));
        }
        lines.push(line);
    }
    lines.join("\n")
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unavailable_server_line_keeps_no_control_character() {
        let name = "ev\u{1b}il\u{7}\nna\u{9b}me";
        let mut snapshot =
            crate::service_snapshot::build_mcp_server_snapshot(name, None, None, None, 0.0);
        for (error, expected) in [
            (
                format!("MCP server {name} failed during connect: refused\r\nsee\u{1b}log"),
                "MCP server evilname failed during connect: refused; see; log",
            ),
            (
                format!(
                    "MCP server {name} failed during connect: MCP server {name} failed during connect: refused"
                ),
                "MCP server evilname failed during connect: refused",
            ),
            (
                "sign in".to_owned(),
                "MCP server evilname is not available: sign in",
            ),
        ] {
            snapshot.last_error = Some(error);
            assert_eq!(
                format_unavailable_server(&snapshot).as_deref(),
                Some(expected)
            );
        }
    }
}
