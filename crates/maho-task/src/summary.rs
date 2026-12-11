//! The model-facing `<task-result>` envelope of a settled run (ported from oh-my-pi
//! `task/result-summary.ts` and `prompts/tools/task-summary.md`): status, duration, error, the
//! output inline or a head preview with a pointer to the full output.
use crate::record::{TaskRecord, TaskStatus};

/// Largest output inlined whole.
pub const INLINE_OUTPUT_CHARS: usize = 12_000;
/// Head shown for a larger output.
pub const PREVIEW_CHARS: usize = 5_000;

/// Escapes the envelope's own tags inside child text.
pub fn escape_tags(text: &str) -> String {
    text.replace("<task-result", "&lt;task-result")
        .replace("</task-result", "&lt;/task-result")
}

/// Preview head: prefers a line boundary when one is in the second half of the window.
fn preview_head(output: &str) -> &str {
    let mut end = PREVIEW_CHARS.min(output.len());
    while !output.is_char_boundary(end) {
        end -= 1;
    }
    let slice = &output[..end];
    match slice.rfind('\n') {
        Some(newline) if newline >= end / 2 => &slice[..newline],
        _ => slice,
    }
}

/// Human duration (`850ms`, `12.3s`, `4m05s`).
pub fn format_duration(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1_000.0)
    } else {
        format!("{}m{:02}s", ms / 60_000, (ms % 60_000) / 1_000)
    }
}

fn status_label(record: &TaskRecord) -> String {
    match record.status {
        TaskStatus::Failed => match record.exit_code {
            Some(code) => format!("failed (exit {code})"),
            None => "failed".to_owned(),
        },
        other => other.as_str().to_owned(),
    }
}

/// Formats a well-formed `<task-result>` envelope wrapping `body` directly inside `<output>`.
pub fn format_result_envelope(record: &TaskRecord, body: &str) -> String {
    let duration = record
        .finished_at_ms
        .map(|end| end.saturating_sub(record.started_at_ms))
        .unwrap_or(0);
    let mut text = format!(
        "<task-result id=\"{}\" agent=\"{}\" status=\"{}\" duration=\"{}\"{}>\n",
        record.id,
        record.agent,
        status_label(record),
        format_duration(duration),
        record
            .model
            .as_deref()
            .map(|model| format!(" model=\"{model}\""))
            .unwrap_or_default()
    );
    if let Some(error) = record.error.as_deref().filter(|e| !e.is_empty()) {
        text.push_str(&format!("<error>{}</error>\n", escape_tags(error)));
    }
    let trimmed = body.trim();
    if trimmed.is_empty() {
        text.push_str("<output>\n(no output)\n</output>\n");
    } else {
        text.push_str(&format!("<output>\n{}\n</output>\n", escape_tags(trimmed)));
    }
    if !record.hook_notes.is_empty() {
        text.push_str(&format!(
            "<post-run>\n{}\n</post-run>\n",
            escape_tags(&record.hook_notes.join("\n"))
        ));
    }
    match record.status {
        TaskStatus::Completed
        | TaskStatus::Failed
        | TaskStatus::Cancelled
        | TaskStatus::Interrupted => {
            text.push_str(&format!(
                "<resume>task_resume id=\"{}\" continues this agent with its full context.</resume>\n",
                record.id
            ));
        }
        TaskStatus::Queued | TaskStatus::Running => {}
    }
    text.push_str("</task-result>");
    text
}

/// Renders the envelope for `record` with the run's `output` (and `stderr_tail` used when the
/// output is empty). `output_path` is where the full output can be read.
pub fn format_result(
    record: &TaskRecord,
    output: &str,
    stderr_tail: &str,
    output_path: &str,
) -> String {
    let body = if output.trim().is_empty() {
        stderr_tail.trim()
    } else {
        output.trim()
    };
    if body.len() > INLINE_OUTPUT_CHARS {
        let duration = record
            .finished_at_ms
            .map(|end| end.saturating_sub(record.started_at_ms))
            .unwrap_or(0);
        let mut text = format!(
            "<task-result id=\"{}\" agent=\"{}\" status=\"{}\" duration=\"{}\"{}>\n",
            record.id,
            record.agent,
            status_label(record),
            format_duration(duration),
            record
                .model
                .as_deref()
                .map(|model| format!(" model=\"{model}\""))
                .unwrap_or_default()
        );
        if let Some(error) = record.error.as_deref().filter(|e| !e.is_empty()) {
            text.push_str(&format!("<error>{}</error>\n", escape_tags(error)));
        }
        text.push_str(&format!(
            "<preview full-output=\"{output_path}\" size=\"{}\">\n{}\n</preview>\n",
            body.len(),
            escape_tags(preview_head(body))
        ));
        if !record.hook_notes.is_empty() {
            text.push_str(&format!(
                "<post-run>\n{}\n</post-run>\n",
                escape_tags(&record.hook_notes.join("\n"))
            ));
        }
        match record.status {
            TaskStatus::Completed
            | TaskStatus::Failed
            | TaskStatus::Cancelled
            | TaskStatus::Interrupted => {
                text.push_str(&format!(
                    "<resume>task_resume id=\"{}\" continues this agent with its full context.</resume>\n",
                    record.id
                ));
            }
            TaskStatus::Queued | TaskStatus::Running => {}
        }
        text.push_str("</task-result>");
        text
    } else {
        format_result_envelope(record, body)
    }
}

/// One-line status of a task (for `task_output` and progress text).
pub fn status_line(record: &TaskRecord) -> String {
    format!(
        "{}  {}  agent={}  model={}  runs={}{}  {}",
        record.id,
        status_label(record),
        record.agent,
        record.model.as_deref().unwrap_or("(default)"),
        record.runs,
        if record.background {
            "  background"
        } else {
            ""
        },
        record.description
    )
}

/// Longest activity excerpt in a task row.
pub const ROW_ACTIVITY_CHARS: usize = 50;

/// Elapsed time as `<s>s`, `<m>m<ss>s` or `<h>h<mm>m`.
pub fn format_elapsed(ms: u64) -> String {
    let seconds = ms / 1_000;
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3_600 {
        format!("{}m{:02}s", seconds / 60, seconds % 60)
    } else {
        format!("{}h{:02}m", seconds / 3_600, (seconds % 3_600) / 60)
    }
}

/// Spend as `$0.37`.
pub fn format_spend(cost: f64) -> String {
    format!("${cost:.2}")
}

/// The category (from `model_source`) or the model of a task, and whether a fallback chose it.
fn route(record: &TaskRecord) -> (Option<String>, bool) {
    let fallback = record.model_source.contains("fallback");
    let category = record
        .model_source
        .strip_prefix("category:")
        .map(|rest| rest.split(" (").next().unwrap_or(rest).trim().to_owned())
        .filter(|name| !name.is_empty());
    (category.or_else(|| record.model.clone()), fallback)
}

/// One detailed line per task for `/tasks` and `task_list` (task-integration.md §12.1); parts
/// that are unknown are left out. `now_ms` is the clock for running tasks; `held` says the owning
/// session is held (§6), which active tasks show next to their status.
pub fn task_row(record: &TaskRecord, now_ms: u64, held: bool) -> String {
    let label = record.display_label();
    let mut parts = vec![if label == record.id {
        label.to_owned()
    } else {
        format!("{label} ({})", record.id)
    }];
    parts.push(if held && record.status.is_active() {
        format!("{} (held)", status_label(record))
    } else {
        status_label(record)
    });
    parts.push(record.agent.clone());
    let (route, fallback) = route(record);
    if let Some(route) = route {
        parts.push(route);
    }
    if fallback {
        parts.push("fallback".to_owned());
    }
    parts.push(if record.background { "bg" } else { "fg" }.to_owned());
    let running = record.status == TaskStatus::Running;
    if running && let Some(pid) = record.pid {
        parts.push(format!("pid:{pid}"));
    }
    parts.push(format!("runs:{}", record.runs));
    if let Some(turns) = record.turns {
        parts.push(format!("turns:{turns}"));
    }
    if let Some(tools) = record.tool_calls {
        parts.push(format!("tools:{tools}"));
    }
    if let Some(cost) = record.cost_usd {
        parts.push(format_spend(cost));
    }
    let end = if record.status.is_active() {
        Some(now_ms)
    } else {
        record.finished_at_ms
    };
    if let Some(end) = end {
        parts.push(format_elapsed(end.saturating_sub(record.started_at_ms)));
    }
    let mut row = parts.join("  ");
    if running && let Some(activity) = record.activity.as_deref() {
        row.push_str("  — ");
        row.push_str(&crate::usage::truncate_chars(activity, ROW_ACTIVITY_CHARS));
    }
    row
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::sample;

    #[test]
    fn inline_and_preview() {
        let mut record = sample("Fix");
        record.status = TaskStatus::Completed;
        record.finished_at_ms = Some(1_501);
        let text = format_result(&record, "done <task-result x>", "", "/s/Fix.md");
        assert!(
            text.starts_with(
                "<task-result id=\"Fix\" agent=\"task\" status=\"completed\" duration=\"1.5s\">"
            ),
            "{text}"
        );
        assert!(
            text.contains("<output>\ndone &lt;task-result x>\n</output>"),
            "{text}"
        );
        assert!(text.contains("task_resume id=\"Fix\""));
        let long = format!("{}\n{}", "a".repeat(4_000), "b".repeat(20_000));
        let text = format_result(&record, &long, "", "/s/Fix.md");
        assert!(
            text.contains("<preview full-output=\"/s/Fix.md\""),
            "{text}"
        );
        assert!(!text.contains('b'.to_string().repeat(10).as_str()));
    }

    #[test]
    fn failure_falls_back_to_stderr() {
        let mut record = sample("X");
        record.status = TaskStatus::Failed;
        record.exit_code = Some(2);
        record.error = Some("boom".into());
        let text = format_result(&record, "", "stderr text", "/x");
        assert!(text.contains("status=\"failed (exit 2)\""));
        assert!(text.contains("<error>boom</error>"));
        assert!(text.contains("stderr text"));
    }

    #[test]
    fn durations() {
        assert_eq!(format_duration(850), "850ms");
        assert_eq!(format_duration(245_000), "4m05s");
    }

    /// task-integration.md §12.2 test 2.
    #[test]
    fn given_a_running_task_with_live_counters_then_its_row_shows_them() {
        let mut record = sample("Probe");
        record.pid = Some(4711);
        record.turns = Some(4);
        record.tool_calls = Some(7);
        record.cost_usd = Some(0.37);
        record.activity = Some(format!("bash {}", "y".repeat(100)));
        record.started_at_ms = 1_000;
        let row = task_row(&record, 126_000, false);
        for part in [
            "pid:4711",
            "turns:4",
            "tools:7",
            "$0.37",
            "2m05s",
            "— bash y",
        ] {
            assert!(row.contains(part), "{part} missing in {row}");
        }
        let excerpt = row.rsplit("— ").next().expect("excerpt");
        assert!(excerpt.chars().count() <= ROW_ACTIVITY_CHARS, "{excerpt}");
    }

    /// task-integration.md §12.2 test 4.
    #[test]
    fn given_a_fallback_model_source_then_the_row_says_fallback() {
        let mut record = sample("Q");
        record.status = TaskStatus::Completed;
        record.finished_at_ms = Some(7_201_000);
        record.model_source = "category:quick (fallback)".into();
        let row = task_row(&record, 0, false);
        assert!(row.contains("quick"), "{row}");
        assert!(row.contains("fallback"), "{row}");
        assert!(row.contains("2h00m"), "{row}");
        assert!(!row.contains("pid:"), "{row}");
    }

    #[test]
    fn given_a_named_task_then_the_row_shows_the_label_and_the_id() {
        let mut record = sample("Fix-2");
        record.name = Some("Fix".into());
        assert!(task_row(&record, 1, false).starts_with("Fix (Fix-2)"));
        record.name = None;
        record.description = String::new();
        assert!(task_row(&record, 1, false).starts_with("Fix-2  running"));
    }

    /// RevTask #10 (task-integration.md §12.1): an active task of a held session says so; a
    /// settled one does not.
    #[test]
    fn given_a_held_session_then_active_rows_say_held() {
        let mut record = sample("Wait");
        assert!(task_row(&record, 1, true).contains("running (held)"));
        assert!(!task_row(&record, 1, false).contains("held"));
        record.status = TaskStatus::Completed;
        record.finished_at_ms = Some(2);
        assert!(!task_row(&record, 3, true).contains("held"));
    }
}
