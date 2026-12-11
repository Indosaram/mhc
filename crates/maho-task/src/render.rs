//! Transcript rendering of the delegation messages and tools
//! (`docs/cleanroom/specs/task-integration.md` §7.1, §7.2): one status row per task, collapsed
//! previews, and a dimmed text fallback for any message whose details have an unexpected shape.
use crate::summary::format_spend;
use crate::usage::one_line;
use maho_ext_api::{
    AgentToolResult, Component, ContentBlock, CustomMessage, MessageRenderOptions, MessageRenderer,
    Theme, ToolContent, ToolRenderers,
};
use maho_tui::utils::{truncate_to_width, wrap_text_with_ansi};
use serde_json::Value;
use std::sync::Arc;

/// Lines shown of a collapsed tool result.
pub const PREVIEW_LINES: usize = 8;

/// Custom types the old build wrote into session files; rendered read-only so old sessions
/// replay styled (interface facts).
pub const LEGACY_COMPLETION_TYPE: &str = "senpi-task.completion";
pub const LEGACY_CATEGORY_TYPE: &str = "senpi-task.category-unavailable";
pub const LEGACY_LIVENESS_TYPE: &str = "senpi-task.team-member-liveness";
pub const LEGACY_USAGE_TYPE: &str = "senpi-task.usage";
pub const LEGACY_WAKE_TYPE: &str = "omo-senpi:wake";
/// Message types rendered here that later sections produce (§13, §14).
pub const CATEGORY_UNAVAILABLE_TYPE: &str = "task-category-unavailable";
pub const USAGE_TYPE: &str = "task-usage";
/// A warning about a task a feature started (a missing skill, an ignored option).
pub const TASK_NOTE_TYPE: &str = "task-note";
/// Message types of the addons layered on the task machinery.
pub const TEAM_UPDATE_TYPE: &str = "team-update";
pub const WORKFLOW_UPDATE_TYPE: &str = "workflow-update";
pub const WORKPOOL_AGGREGATE_TYPE: &str = "workpool-aggregate";

/// Status rows (never wrapped: cut to the width with an ellipsis) above an optional wrapped body.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rows {
    pub rows: Vec<String>,
    pub body: Vec<String>,
}

impl Component for Rows {
    fn render(&mut self, width: usize) -> Vec<String> {
        let width = width.max(1);
        let mut lines: Vec<String> = self
            .rows
            .iter()
            .map(|row| truncate_to_width(row, width, "…", false))
            .collect();
        for line in &self.body {
            lines.extend(wrap_text_with_ansi(line, width));
        }
        lines
    }
}

fn message_text(content: &[ToolContent]) -> String {
    content
        .iter()
        .filter_map(|part| match part {
            ToolContent::Text { text, .. } => Some(text.as_str()),
            ToolContent::Image { .. } => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn result_text(result: &AgentToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The text of a message, dimmed, line by line.
fn dim_text(theme: &Theme, text: &str) -> Rows {
    Rows {
        rows: Vec::new(),
        body: text.lines().map(|line| theme.fg("dim", line)).collect(),
    }
}

/// The attributes of one `<task-result ...>` header.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResultHeader {
    pub id: String,
    pub agent: Option<String>,
    pub status: String,
    pub duration: Option<String>,
    pub model: Option<String>,
}

/// Every `<task-result>` header in `text`, in order.
pub fn result_headers(text: &str) -> Vec<ResultHeader> {
    let mut headers = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("<task-result ") {
        let after = &rest[start + "<task-result ".len()..];
        let Some(end) = after.find('>') else {
            break;
        };
        let attributes = parse_attributes(&after[..end]);
        let get = |key: &str| {
            attributes
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.clone())
        };
        if let (Some(id), Some(status)) = (get("id"), get("status")) {
            headers.push(ResultHeader {
                id,
                agent: get("agent"),
                status,
                duration: get("duration"),
                model: get("model"),
            });
        }
        rest = &after[end..];
    }
    headers
}

fn parse_attributes(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = text.trim();
    while let Some(eq) = rest.find("=\"") {
        let name = rest[..eq].trim().to_owned();
        let value_start = eq + 2;
        let Some(len) = rest[value_start..].find('"') else {
            break;
        };
        out.push((name, rest[value_start..value_start + len].to_owned()));
        rest = rest[value_start + len + 1..].trim_start();
    }
    out
}

/// Glyph and theme colour of a task status (`failed (exit 3)` counts as failed).
fn status_style(status: &str) -> (&'static str, &'static str) {
    let word = status.split_whitespace().next().unwrap_or_default();
    match word {
        "completed" => ("✓", "success"),
        "failed" | "interrupted" => ("✗", "error"),
        "cancelled" => ("■", "warning"),
        "running" | "queued" | "pending" => ("●", "accent"),
        "paused" => ("‖", "warning"),
        _ => ("•", "muted"),
    }
}

/// One status row: glyph, id, agent, model, duration, spend.
pub fn status_row(theme: &Theme, header: &ResultHeader, cost: Option<f64>) -> String {
    let (glyph, color) = status_style(&header.status);
    let mut parts = vec![
        theme.fg(color, &format!("{glyph} {}", header.id)),
        theme.fg(color, &header.status),
    ];
    for extra in [&header.agent, &header.model, &header.duration]
        .into_iter()
        .flatten()
    {
        parts.push(theme.fg("muted", extra));
    }
    if let Some(cost) = cost {
        parts.push(theme.fg("muted", &format_spend(cost)));
    }
    parts.join("  ")
}

/// Spend of task `id` from a wake's `details.tasks` entries.
fn detail_cost(details: Option<&Value>, id: &str) -> Option<f64> {
    details?
        .get("tasks")?
        .as_array()?
        .iter()
        .find(|task| task.get("task_id").and_then(Value::as_str) == Some(id))?
        .get("cost_usd")?
        .as_f64()
}

/// `task-result` (and the legacy completion type): one row per task, the overflow pointer, and
/// when expanded the message text.
pub fn task_result_rows(message: &CustomMessage, expanded: bool, theme: &Theme) -> Rows {
    let text = message_text(&message.content);
    let headers = result_headers(&text);
    if headers.is_empty() {
        return dim_text(theme, &text);
    }
    let details = message.details.as_ref();
    let mut rows: Vec<String> = headers
        .iter()
        .map(|header| status_row(theme, header, detail_cost(details, &header.id)))
        .collect();
    let overflow = details
        .and_then(|details| details.get("overflow_count"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if overflow > 0 {
        let manifest = details
            .and_then(|details| details.get("manifest_uri"))
            .and_then(Value::as_str)
            .unwrap_or("the overflow manifest");
        rows.push(theme.fg("dim", &format!("{overflow} more in {manifest}")));
    }
    Rows {
        rows,
        body: if expanded {
            text.lines().map(str::to_owned).collect()
        } else {
            Vec::new()
        },
    }
}

fn str_field<'a>(details: &'a Value, key: &str) -> Option<&'a str> {
    details
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

/// A row from `details`, a dim second line from the text, and the full text when expanded; the
/// dimmed text alone when the details do not have the expected shape.
fn notice_rows(
    theme: &Theme,
    message: &CustomMessage,
    expanded: bool,
    color: &str,
    row: impl FnOnce(&Value) -> Option<String>,
) -> Rows {
    let text = message_text(&message.content);
    let Some(row) = message.details.as_ref().and_then(row) else {
        return dim_text(theme, &text);
    };
    let mut rows = vec![theme.fg(color, &row)];
    if expanded {
        return Rows {
            rows,
            body: text.lines().map(str::to_owned).collect(),
        };
    }
    let first = one_line(&text);
    if !first.is_empty() && first != row {
        rows.push(theme.fg("dim", &first));
    }
    Rows {
        rows,
        body: Vec::new(),
    }
}

fn team_row(details: &Value) -> Option<String> {
    let team = str_field(details, "team")?;
    let state = str_field(details, "status").or_else(|| str_field(details, "event"))?;
    Some(match str_field(details, "member") {
        Some(member) => format!("[team {team}] {member} {state}"),
        None => format!("[team {team}] {state}"),
    })
}

fn workflow_row(details: &Value) -> Option<String> {
    let run = str_field(details, "run_id")?;
    match str_field(details, "node_id") {
        Some(node) => Some(format!(
            "workflow {run}  node {node} {}",
            str_field(details, "state")?
        )),
        None => Some(format!("workflow {run}  {}", str_field(details, "status")?)),
    }
}

fn workpool_row(details: &Value) -> Option<String> {
    let pool = str_field(details, "pool_id")?;
    let results: Vec<&Value> = match details.get("results")? {
        Value::Object(map) => map.values().collect(),
        Value::Array(items) => items.iter().collect(),
        _ => return None,
    };
    let failed = results
        .iter()
        .filter(|result| result.get("error").is_some())
        .count();
    Some(format!(
        "workpool {pool}  {}/{failed}/{} ok/failed/total",
        results.len() - failed,
        results.len()
    ))
}

fn category_row(details: &Value) -> Option<String> {
    str_field(details, "category").map(|category| format!("⚠ category {category} unavailable"))
}

/// A warning row with the first line of the text (no details needed).
fn text_row(theme: &Theme, message: &CustomMessage, color: &str, expanded: bool) -> Rows {
    let text = message_text(&message.content);
    if expanded {
        return Rows {
            rows: Vec::new(),
            body: text.lines().map(|line| theme.fg(color, line)).collect(),
        };
    }
    Rows {
        rows: vec![theme.fg(color, &one_line(&text))],
        body: Vec::new(),
    }
}

/// The renderer of `custom_type`, `None` for a type this crate does not render.
pub fn message_rows(
    custom_type: &str,
    message: &CustomMessage,
    options: &MessageRenderOptions,
    theme: &Theme,
) -> Option<Rows> {
    let expanded = options.expanded;
    Some(match custom_type {
        crate::extension::RESULT_MESSAGE_TYPE | LEGACY_COMPLETION_TYPE => {
            task_result_rows(message, expanded, theme)
        }
        TEAM_UPDATE_TYPE => notice_rows(theme, message, expanded, "accent", team_row),
        WORKFLOW_UPDATE_TYPE => notice_rows(theme, message, expanded, "accent", workflow_row),
        WORKPOOL_AGGREGATE_TYPE => notice_rows(theme, message, expanded, "accent", workpool_row),
        CATEGORY_UNAVAILABLE_TYPE | LEGACY_CATEGORY_TYPE => {
            match message.details.as_ref().and_then(category_row) {
                Some(_) => notice_rows(theme, message, expanded, "warning", category_row),
                None => text_row(theme, message, "warning", expanded),
            }
        }
        LEGACY_LIVENESS_TYPE | TASK_NOTE_TYPE => text_row(theme, message, "warning", expanded),
        LEGACY_WAKE_TYPE => text_row(theme, message, "dim", expanded),
        USAGE_TYPE | LEGACY_USAGE_TYPE => Rows::default(),
        _ => return None,
    })
}

/// Every message type this crate renders.
pub const MESSAGE_TYPES: &[&str] = &[
    crate::extension::RESULT_MESSAGE_TYPE,
    TEAM_UPDATE_TYPE,
    WORKFLOW_UPDATE_TYPE,
    WORKPOOL_AGGREGATE_TYPE,
    CATEGORY_UNAVAILABLE_TYPE,
    USAGE_TYPE,
    TASK_NOTE_TYPE,
    LEGACY_COMPLETION_TYPE,
    LEGACY_CATEGORY_TYPE,
    LEGACY_LIVENESS_TYPE,
    LEGACY_USAGE_TYPE,
    LEGACY_WAKE_TYPE,
];

/// The message renderer registered for `custom_type`.
pub fn message_renderer(custom_type: &'static str) -> MessageRenderer {
    Arc::new(move |message, options, theme| {
        message_rows(custom_type, message, options, theme)
            .map(|rows| Box::new(rows) as Box<dyn Component>)
    })
}

fn arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// `agent · model|category · name — first line of the task`.
fn task_item_line(item: &Value) -> String {
    let mut parts = vec![
        arg(item, "agent")
            .unwrap_or(crate::agents::DEFAULT_AGENT)
            .to_owned(),
    ];
    if let Some(route) = arg(item, "model").or_else(|| arg(item, "category")) {
        parts.push(route.to_owned());
    }
    if let Some(name) = arg(item, "name") {
        parts.push(name.to_owned());
    }
    let mut line = parts.join(" · ");
    let task = one_line(arg(item, "task").unwrap_or_default());
    if !task.is_empty() {
        line.push_str(" — ");
        line.push_str(&task);
    }
    if item.get("background").and_then(Value::as_bool) == Some(true) {
        line.push_str("  [background]");
    }
    line
}

/// The call lines of the `task` tool: one line, or `N tasks` plus one line per item.
pub fn task_call_lines(args: &Value) -> Vec<String> {
    match args.get("tasks").and_then(Value::as_array) {
        Some(items) if !items.is_empty() => {
            let background = args.get("background").and_then(Value::as_bool) == Some(true);
            let mut lines = vec![format!(
                "task  {} tasks{}",
                items.len(),
                if background { "  [background]" } else { "" }
            )];
            lines.extend(
                items
                    .iter()
                    .map(|item| format!("  • {}", task_item_line(item))),
            );
            lines
        }
        _ => vec![format!("task  {}", task_item_line(args))],
    }
}

/// One-line call summary of the other delegation tools and the addon tools.
pub fn tool_call_line(tool: &str, args: &Value) -> String {
    let mut line = tool.to_owned();
    if tool == "task_send" {
        if let Some(to) = arg(args, "to") {
            line.push_str(&format!(" → {to}"));
        }
        let length = args
            .get("message")
            .and_then(Value::as_str)
            .map_or(0, |message| message.chars().count());
        line.push_str(&format!("  ({length} chars)"));
        return line;
    }
    for key in [
        "action", "op", "id", "run_id", "pool_id", "name", "team", "member", "to",
    ] {
        if let Some(value) = arg(args, key) {
            line.push(' ');
            line.push_str(&one_line(value));
        }
    }
    if let Some(items) = args.get("items").and_then(Value::as_array) {
        line.push_str(&format!("  {} items", items.len()));
    }
    line
}

/// The result rows of a delegation tool: status rows for `<task-result>` envelopes, else the
/// text; collapsed to [`PREVIEW_LINES`] lines unless expanded or still running.
pub fn tool_result_rows(theme: &Theme, text: &str, expanded: bool, is_error: bool) -> Rows {
    let headers = result_headers(text);
    let rows: Vec<String> = headers
        .iter()
        .map(|header| status_row(theme, header, None))
        .collect();
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| {
            let trimmed = line.trim_start();
            !(trimmed.starts_with("<task-result")
                || trimmed.starts_with("</task-result")
                || trimmed.starts_with("<output>")
                || trimmed.starts_with("</output>")
                || trimmed.starts_with("<resume>"))
        })
        .collect();
    let color = if is_error { "error" } else { "toolOutput" };
    let shown = if expanded {
        lines.len()
    } else {
        lines.len().min(PREVIEW_LINES)
    };
    let mut body: Vec<String> = lines[..shown]
        .iter()
        .map(|line| theme.fg(color, line))
        .collect();
    if shown < lines.len() {
        body.push(theme.fg("dim", &format!("… {} more lines", lines.len() - shown)));
    }
    Rows { rows, body }
}

/// A status word coloured with its glyph (`✓ completed`).
fn status_word(theme: &Theme, status: &str) -> String {
    let (glyph, color) = status_style(status);
    theme.fg(color, &format!("{glyph} {status}"))
}

/// `state count` pairs of a `{state: count}` map, in the map's order, zero counts left out.
fn count_line(counts: &serde_json::Map<String, Value>) -> Option<String> {
    let parts: Vec<String> = counts
        .iter()
        .filter_map(|(state, count)| {
            count
                .as_u64()
                .filter(|count| *count > 0)
                .map(|count| format!("{count} {state}"))
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// `workflow` result: the run's status row and its node counts.
fn workflow_result_rows(theme: &Theme, details: &Value) -> Option<Vec<String>> {
    let snapshot = details
        .get("snapshot")
        .filter(|snapshot| snapshot.is_object());
    let source = snapshot.unwrap_or(details);
    let run = str_field(source, "run_id").or_else(|| str_field(details, "run_id"))?;
    let status = str_field(source, "status")?;
    let row = match str_field(source, "name") {
        Some(name) => format!("workflow {name} ({run})  {}", status_word(theme, status)),
        None => format!("workflow {run}  {}", status_word(theme, status)),
    };
    let mut rows = vec![row];
    if let Some(counts) = source.get("counts").and_then(Value::as_object) {
        let total = source.get("total").and_then(Value::as_u64).unwrap_or(0);
        let done = counts.get("completed").and_then(Value::as_u64).unwrap_or(0);
        let mut line = format!("{done}/{total} nodes done");
        if let Some(by_state) = count_line(counts) {
            line.push_str(&format!("  ({by_state})"));
        }
        rows.push(theme.fg("muted", &line));
    }
    Some(rows)
}

/// `workpool` result: the pool's status row and its item counts.
fn workpool_result_rows(theme: &Theme, details: &Value) -> Option<Vec<String>> {
    let pool = str_field(details, "pool_id")?;
    let mut row = format!("workpool {pool}");
    if let Some(status) = str_field(details, "status") {
        row.push_str(&format!("  {}", status_word(theme, status)));
    }
    let mut rows = vec![row];
    if let Some(pushed) = details.get("item_ids").and_then(Value::as_array) {
        rows.push(theme.fg("muted", &format!("{} items pushed", pushed.len())));
    } else if let Some(items) = details.get("items").and_then(Value::as_array) {
        let mut counts = serde_json::Map::new();
        for item in items {
            let status = str_field(item, "status").unwrap_or("unknown");
            let count = counts.get(status).and_then(Value::as_u64).unwrap_or(0);
            counts.insert(status.to_owned(), Value::from(count + 1));
        }
        let mut line = format!("{} items", items.len());
        if let Some(by_status) = count_line(&counts) {
            line.push_str(&format!("  ({by_status})"));
        }
        rows.push(theme.fg("muted", &line));
    }
    Some(rows)
}

/// `team_*` result: the team row, then one row per line of the answer (one per member for the
/// listing tools), collapsed to [`PREVIEW_LINES`] rows.
fn team_result_rows(
    theme: &Theme,
    details: &Value,
    text: &str,
    expanded: bool,
) -> Option<Vec<String>> {
    let team = str_field(details, "team")?;
    let mut row = format!("[team {team}]");
    if let Some(status) = str_field(details, "status") {
        row.push_str(&format!("  {}", status_word(theme, status)));
    }
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    let shown = if expanded {
        lines.len()
    } else {
        lines.len().min(PREVIEW_LINES)
    };
    let mut rows = vec![theme.fg("accent", &row)];
    rows.extend(
        lines[..shown]
            .iter()
            .map(|line| theme.fg("toolOutput", line)),
    );
    if shown < lines.len() {
        rows.push(theme.fg("dim", &format!("… {} more lines", lines.len() - shown)));
    }
    Some(rows)
}

/// The result rows of an addon tool (`workflow`, `workpool`, `team_*`; §7.2) from its details;
/// `None` when the tool has no own rows or the details do not have the expected shape, which
/// keeps the generic text rows.
pub fn addon_result_rows(
    tool: &str,
    theme: &Theme,
    details: &Value,
    text: &str,
    expanded: bool,
) -> Option<Rows> {
    let rows = match tool {
        "workflow" => workflow_result_rows(theme, details)?,
        "workpool" => workpool_result_rows(theme, details)?,
        tool if tool.starts_with("team_") => {
            return team_result_rows(theme, details, text, expanded).map(|rows| Rows {
                rows,
                body: Vec::new(),
            });
        }
        _ => return None,
    };
    Some(Rows {
        rows,
        body: if expanded {
            text.lines()
                .map(|line| theme.fg("toolOutput", line))
                .collect()
        } else {
            Vec::new()
        },
    })
}

/// Renderers of a delegation tool (`task`, the other task tools, and addon tools).
pub fn tool_renderers(tool: &str) -> ToolRenderers<(), Value> {
    let call_tool = tool.to_owned();
    let result_tool = tool.to_owned();
    ToolRenderers {
        render_call: Some(Arc::new(move |args, theme, _context| {
            let lines = if call_tool == "task" {
                task_call_lines(args)
            } else {
                vec![tool_call_line(&call_tool, args)]
            };
            let mut rows = lines.into_iter();
            let title = rows.next().unwrap_or_default();
            Box::new(Rows {
                rows: std::iter::once(theme.fg("toolTitle", &theme.bold(&title)))
                    .chain(rows.map(|line| theme.fg("muted", &line)))
                    .collect(),
                body: Vec::new(),
            })
        })),
        render_result: Some(Arc::new(move |result, options, theme, context| {
            let text = result_text(result);
            if options.is_partial {
                return Box::new(Rows {
                    rows: text.lines().map(|line| theme.fg("muted", line)).collect(),
                    body: Vec::new(),
                });
            }
            if !context.is_error
                && let Some(rows) = addon_result_rows(
                    &result_tool,
                    theme,
                    &result.details,
                    &text,
                    options.expanded,
                )
            {
                return Box::new(rows);
            }
            Box::new(tool_result_rows(
                theme,
                &text,
                options.expanded,
                context.is_error,
            ))
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_tui::utils::visible_width;
    use serde_json::json;

    fn message(custom_type: &str, text: &str, details: Option<Value>) -> CustomMessage {
        CustomMessage {
            custom_type: custom_type.to_owned(),
            content: vec![ToolContent::text(text)],
            display: true,
            details,
        }
    }

    fn render(custom_type: &str, message: &CustomMessage, width: usize) -> Vec<String> {
        let renderer = message_renderer(match custom_type {
            "task-result" => crate::extension::RESULT_MESSAGE_TYPE,
            "senpi-task.completion" => LEGACY_COMPLETION_TYPE,
            "team-update" => TEAM_UPDATE_TYPE,
            "workflow-update" => WORKFLOW_UPDATE_TYPE,
            "workpool-aggregate" => WORKPOOL_AGGREGATE_TYPE,
            _ => CATEGORY_UNAVAILABLE_TYPE,
        });
        let mut component = renderer(message, &MessageRenderOptions::default(), &Theme::default())
            .expect("rendered");
        component.render(width)
    }

    fn envelope(id: &str) -> String {
        format!(
            "<task-result id=\"{id}\" agent=\"task\" status=\"completed\" duration=\"12.3s\" model=\"provider/a-rather-long-model-name\">\n<output>\nall done\n</output>\n</task-result>"
        )
    }

    /// §7.4 test 1: two completed tasks at width 60.
    #[test]
    fn given_two_completed_tasks_when_rendered_at_60_columns_then_two_bounded_rows_name_them() {
        let text = format!("{}\n{}", envelope("FixLogin"), envelope("AddTests"));
        let details = json!({"batch_id": "b", "inline_count": 2, "overflow_count": 0, "tasks": [
            {"task_id": "FixLogin", "status": "completed", "file_uri": null, "truncated": false, "cost_usd": 0.15},
            {"task_id": "AddTests", "status": "completed", "file_uri": null, "truncated": false}
        ]});
        let lines = render(
            "task-result",
            &message("task-result", &text, Some(details)),
            60,
        );
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].contains("FixLogin"));
        assert!(lines[1].contains("AddTests"));
        assert!(lines.iter().all(|line| visible_width(line) <= 60));
        let wide = render(
            "task-result",
            &message(
                "task-result",
                &envelope("FixLogin"),
                Some(json!({"tasks": [
                {"task_id": "FixLogin", "cost_usd": 0.15}]})),
            ),
            200,
        );
        assert!(wide[0].contains("$0.15"), "{wide:?}");
    }

    /// §7.4 test 2: a legacy completion with plain text and empty details.
    #[test]
    fn given_a_legacy_completion_with_plain_text_then_it_renders_the_text() {
        let lines = render(
            "senpi-task.completion",
            &message("senpi-task.completion", "Task X finished.", Some(json!({}))),
            80,
        );
        assert!(lines.iter().any(|line| line.contains("Task X finished.")));
    }

    #[test]
    fn given_an_overflowing_batch_then_a_dim_pointer_row_follows() {
        let details = json!({"overflow_count": 3, "manifest_uri": "local:///m.json", "tasks": []});
        let lines = render(
            "task-result",
            &message("task-result", &envelope("A"), Some(details)),
            80,
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("3 more in local:///m.json"))
        );
    }

    /// §7.4 test 5: unknown details shapes fall back to the text.
    #[test]
    fn given_unknown_details_shapes_then_every_type_falls_back_to_text() {
        for custom_type in [
            "team-update",
            "workflow-update",
            "workpool-aggregate",
            "task-category-unavailable",
        ] {
            let lines = render(
                custom_type,
                &message(custom_type, "plain words", Some(json!(["odd"]))),
                80,
            );
            assert!(
                lines.iter().any(|line| line.contains("plain words")),
                "{custom_type}: {lines:?}"
            );
        }
    }

    #[test]
    fn given_known_details_then_addon_rows_summarize_them() {
        let team = render(
            "team-update",
            &message(
                "team-update",
                "member a finished",
                Some(json!({"team": "crew", "member": "a", "id": "crew-a", "status": "completed"})),
            ),
            80,
        );
        assert!(team[0].contains("[team crew] a completed"), "{team:?}");
        let pool = render(
            "workpool-aggregate",
            &message(
                "workpool-aggregate",
                "pool closed",
                Some(json!({"pool_id": "p1", "generation": 1, "results": {
                    "k1": {"data": 1}, "k2": {"error": {"code": "x", "message": "y"}}}})),
            ),
            80,
        );
        assert!(pool[0].contains("workpool p1  1/1/2"), "{pool:?}");
    }

    #[test]
    fn given_the_usage_message_then_nothing_is_shown() {
        let renderer = message_renderer(USAGE_TYPE);
        let mut component = renderer(
            &message(USAGE_TYPE, "guidance", None),
            &MessageRenderOptions::default(),
            &Theme::default(),
        )
        .expect("rendered");
        assert!(component.render(80).is_empty());
    }

    /// §7.4 test 4: a batch call lists every item.
    #[test]
    fn given_a_batch_call_then_the_call_lists_both_items() {
        let lines = task_call_lines(&json!({"tasks": [
            {"task": "first thing\nmore", "agent": "explore"},
            {"task": "second thing", "category": "quick", "name": "Second"}
        ]}));
        assert_eq!(lines[0], "task  2 tasks");
        assert!(lines[1].contains("explore") && lines[1].contains("first thing"));
        assert!(!lines[1].contains("more"));
        assert!(
            lines[2].contains("quick · Second — second thing"),
            "{lines:?}"
        );
    }

    #[test]
    fn given_a_long_result_then_the_collapsed_preview_keeps_eight_lines() {
        let body = (0..20)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let text = format!(
            "<task-result id=\"T\" agent=\"task\" status=\"failed (exit 3)\" duration=\"1s\">\n<output>\n{body}\n</output>\n</task-result>"
        );
        let rows = tool_result_rows(&Theme::default(), &text, false, false);
        assert_eq!(rows.rows.len(), 1);
        assert!(rows.rows[0].contains("✗ T"));
        assert_eq!(rows.body.len(), PREVIEW_LINES + 1);
        let expanded = tool_result_rows(&Theme::default(), &text, true, false);
        assert_eq!(expanded.body.len(), 20);
    }

    /// §7.2 (RevTask A10): `workflow`, `workpool` and `team_*` results get their own rows.
    #[test]
    fn given_addon_tool_results_then_each_gets_its_own_rows() {
        let theme = Theme::default();
        let workflow = addon_result_rows(
            "workflow",
            &theme,
            &json!({"kind": "started", "run_id": "wf_1", "snapshot": {
                "run_id": "wf_1", "name": "release", "status": "running",
                "counts": {"completed": 2, "running": 1}, "total": 4}}),
            "Started workflow release",
            false,
        )
        .expect("workflow rows");
        assert!(
            workflow.rows[0].contains("workflow release (wf_1)"),
            "{:?}",
            workflow.rows
        );
        assert!(workflow.rows[0].contains("running"));
        assert!(
            workflow.rows[1].contains("2/4 nodes done"),
            "{:?}",
            workflow.rows
        );
        assert!(workflow.body.is_empty());

        let pool = addon_result_rows(
            "workpool",
            &theme,
            &json!({"pool_id": "p1", "status": "open", "items": [
                {"status": "completed"}, {"status": "completed"}, {"status": "queued"}]}),
            "{}",
            false,
        )
        .expect("workpool rows");
        assert!(pool.rows[0].contains("workpool p1"), "{:?}", pool.rows);
        assert!(pool.rows[1].contains("3 items") && pool.rows[1].contains("2 completed"));

        let team = addon_result_rows(
            "team_create",
            &theme,
            &json!({"team": "crew", "ids": ["a"]}),
            "Team crew created with 2 members:\n- a → task crew-a (started)\n- b → pending",
            false,
        )
        .expect("team rows");
        assert!(team.rows[0].contains("[team crew]"), "{:?}", team.rows);
        assert!(team.rows.iter().any(|row| row.contains("- b → pending")));

        assert!(
            addon_result_rows("workflow", &theme, &json!({"kind": "sent"}), "x", false).is_none()
        );
        assert!(addon_result_rows("task_list", &theme, &json!({}), "x", false).is_none());
    }

    #[test]
    fn given_workpool_ops_then_the_call_names_the_op() {
        assert_eq!(
            tool_call_line(
                "workpool",
                &json!({"op": "push", "pool_id": "p1", "items": [{}, {}]})
            ),
            "workpool push p1  2 items"
        );
    }

    #[test]
    fn given_task_send_then_the_call_names_the_target_and_length() {
        assert_eq!(
            tool_call_line("task_send", &json!({"to": "Fix", "message": "hello"})),
            "task_send → Fix  (5 chars)"
        );
        assert_eq!(
            tool_call_line("workflow", &json!({"action": "status", "run_id": "r1"})),
            "workflow status r1"
        );
    }
}
