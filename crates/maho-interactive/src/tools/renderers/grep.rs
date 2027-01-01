//! Port of `core/tools/renderers/grep.ts`.
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use maho_tools::definition::ToolResult;
use maho_tools::grep::format::{display_path, incomplete_headline};
use maho_tui::components::text::Text;
use serde_json::Value;

use super::{RenderedComponent, ToolRenderContext, ToolRenderResultOptions, ToolRenderers};
use crate::components::keybinding_hints::key_hint;
use crate::theme::{Theme, ThemeColor};
use crate::tools::render_utils::{
    get_text_output, invalid_arg_text, link_path, render_tool_path, str_value,
};

const COLLAPSED_LINE_BUDGET: usize = 15;

fn is_v1_details(details: &Value) -> bool {
    details.get("version").and_then(Value::as_u64) == Some(1)
        && details.get("matches").and_then(Value::as_array).is_some()
}

fn format_call_paths(path: Option<&Value>, theme: &Theme, cwd: &str) -> String {
    match path {
        Some(Value::Array(entries)) => {
            if entries.is_empty() || entries.iter().any(|entry| !entry.is_string()) {
                return invalid_arg_text(theme);
            }
            entries
                .iter()
                .filter_map(|entry| entry.as_str())
                .map(|entry| render_tool_path(Some(entry.to_owned()), theme, cwd, Some(".")))
                .collect::<Vec<_>>()
                .join(", ")
        }
        Some(value) => render_tool_path(str_value(Some(value)).flatten(), theme, cwd, Some(".")),
        None => render_tool_path(Some(String::new()), theme, cwd, Some(".")),
    }
}

fn format_call_globs(glob: Option<&Value>) -> Option<String> {
    let glob = glob?;
    let values: Vec<&Value> = match glob {
        Value::Array(values) => values.iter().collect(),
        value => vec![value],
    };
    let joined = values
        .iter()
        .filter_map(|entry| entry.as_str())
        .collect::<Vec<_>>()
        .join(",");
    if joined.is_empty() {
        None
    } else {
        Some(joined)
    }
}

fn format_grep_call(args: Option<&Value>, theme: &Theme, cwd: &str) -> String {
    let pattern = args
        .and_then(|args| str_value(args.get("pattern")))
        .flatten();
    let invalid_arg = invalid_arg_text(theme);
    let pattern_display = match &pattern {
        None => invalid_arg,
        Some(pattern) => theme.fg(ThemeColor::Accent, &format!("/{pattern}/")),
    };
    let mut text = format!(
        "{} {}{}{}",
        theme.fg(ThemeColor::ToolTitle, &theme.bold("grep")),
        pattern_display,
        theme.fg(ThemeColor::ToolOutput, " in "),
        format_call_paths(args.and_then(|args| args.get("path")), theme, cwd)
    );
    if let Some(glob) = format_call_globs(args.and_then(|args| args.get("glob"))) {
        text += &theme.fg(ThemeColor::ToolOutput, &format!(" {glob}"));
    }
    if let Some(mode) = args
        .and_then(|args| args.get("mode"))
        .and_then(Value::as_str)
        .filter(|mode| !mode.is_empty())
    {
        text += &theme.fg(ThemeColor::ToolOutput, &format!(" {mode}"));
    }
    if let Some(skip) = args
        .and_then(|args| args.get("skip"))
        .and_then(Value::as_u64)
    {
        text += &theme.fg(ThemeColor::ToolOutput, &format!(" skip {skip}"));
    }
    text
}

fn format_file_header(path: &str, theme: &Theme, cwd: &str) -> String {
    link_path(
        &theme.fg(ThemeColor::Accent, &display_path(path)),
        path,
        cwd,
    )
}

fn format_match_row(row: &Value, theme: &Theme) -> String {
    let line = row.get("line").and_then(Value::as_u64).unwrap_or(0);
    let is_context = row
        .get("isContext")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let text = row.get("text").and_then(Value::as_str).unwrap_or_default();
    let row_text = format!("{line}{} {text}", if is_context { "-" } else { ":" });
    if is_context {
        theme.fg(ThemeColor::Dim, &row_text)
    } else {
        theme.fg(ThemeColor::Accent, &row_text)
    }
}

fn no_match_text(details: &Value) -> String {
    match details.get("status").and_then(Value::as_str) {
        Some("pageEnd") => format!(
            "No more results (skip={})",
            details.get("skip").and_then(Value::as_u64).unwrap_or(0)
        ),
        Some("partial") => String::from("0 matches in the files searched so far."),
        _ => match details.get("resumedAfter").and_then(Value::as_str) {
            Some(cursor) => format!("No matches found after {}", Value::from(cursor)),
            None => String::from("No matches found"),
        },
    }
}

struct Group<'a> {
    path: &'a str,
    count: Option<u64>,
    rows: Vec<&'a Value>,
}

fn groups_from_details<'a>(
    details: &'a Value,
    max_groups: Option<usize>,
) -> (Vec<Group<'a>>, usize) {
    let file_matches = details
        .get("fileMatches")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let matches = details
        .get("matches")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if !file_matches.is_empty() {
        let total_groups = file_matches.len();
        let cap = max_groups.map_or(total_groups, |limit| total_groups.min(limit));
        let mut groups: Vec<Group<'a>> = Vec::with_capacity(cap);
        let mut by_path: HashMap<&'a str, usize> = HashMap::with_capacity(cap);
        let mut duplicate_groups: Vec<(usize, usize)> = Vec::new();
        for (idx, file) in file_matches.iter().take(cap).enumerate() {
            let path = file.get("path").and_then(Value::as_str).unwrap_or_default();
            groups.push(Group {
                path,
                count: file.get("count").and_then(Value::as_u64),
                rows: Vec::new(),
            });
            by_path
                .entry(path)
                .and_modify(|&mut first_idx| duplicate_groups.push((first_idx, idx)))
                .or_insert(idx);
        }
        for row in matches {
            if let Some(row_path) = row.get("path").and_then(Value::as_str)
                && let Some(&idx) = by_path.get(row_path)
            {
                groups[idx].rows.push(row);
            }
        }
        for (first_idx, dup_idx) in duplicate_groups {
            groups[dup_idx].rows = groups[first_idx].rows.clone();
        }
        return (groups, total_groups);
    }
    let mut groups: Vec<Group<'a>> = Vec::new();
    let mut total_groups = 0usize;
    let mut last_path: Option<&'a str> = None;
    for row in matches {
        let path = row.get("path").and_then(Value::as_str).unwrap_or_default();
        if last_path == Some(path) {
            if total_groups == groups.len()
                && let Some(last) = groups.last_mut()
            {
                last.rows.push(row);
            }
        } else {
            last_path = Some(path);
            total_groups += 1;
            if max_groups.is_none_or(|limit| groups.len() < limit) {
                groups.push(Group {
                    path,
                    count: None,
                    rows: vec![row],
                });
            }
        }
    }
    (groups, total_groups)
}

fn overflow_hint(remaining: usize, unit: &str, theme: &Theme) -> String {
    format!(
        "{} {}{}",
        theme.fg(ThemeColor::Muted, &format!("... ({remaining} more {unit},")),
        key_hint("app.tools.expand", "to expand", theme),
        theme.fg(ThemeColor::Muted, ")")
    )
}

fn format_grouped_result(
    details: &Value,
    options: ToolRenderResultOptions,
    theme: &Theme,
    cwd: &str,
) -> String {
    let mut lines: Vec<String> = incomplete_headline(details)
        .map(|headline| theme.fg(ThemeColor::Warning, &headline))
        .into_iter()
        .collect();
    let max_groups = (!options.expanded).then_some(COLLAPSED_LINE_BUDGET + 1);
    let (groups, total_groups) = groups_from_details(details, max_groups);
    if groups.is_empty() {
        lines.push(theme.fg(ThemeColor::ToolOutput, &no_match_text(details)));
    } else {
        let mut hidden_groups = 0;
        for (index, group) in groups.iter().enumerate() {
            let mut block: Vec<String> = Vec::new();
            if !lines.is_empty() {
                block.push(String::new());
            }
            let has_visible_rows = if options.expanded {
                !group.rows.is_empty()
            } else {
                group.rows.iter().any(|row| {
                    !row.get("isContext")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                })
            };
            if !has_visible_rows && group.count.is_some() {
                block.push(format!(
                    "{}{}",
                    format_file_header(group.path, theme, cwd),
                    theme.fg(
                        ThemeColor::ToolOutput,
                        &format!(": {}", group.count.unwrap_or(0))
                    )
                ));
            } else {
                block.push(format_file_header(group.path, theme, cwd));
                for &row in &group.rows {
                    if options.expanded
                        || !row
                            .get("isContext")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                    {
                        block.push(format_match_row(row, theme));
                    }
                }
            }
            if !options.expanded
                && !lines.is_empty()
                && lines.len() + block.len() > COLLAPSED_LINE_BUDGET
            {
                hidden_groups = total_groups - index;
                break;
            }
            lines.extend(block);
        }
        if hidden_groups > 0 {
            lines.push(overflow_hint(
                hidden_groups,
                if hidden_groups == 1 { "file" } else { "files" },
                theme,
            ));
        }
    }
    format!("\n{}", lines.join("\n"))
}

fn format_text_fallback(
    result: &ToolResult,
    options: ToolRenderResultOptions,
    theme: &Theme,
    show_images: bool,
) -> String {
    let output = get_text_output(Some(result), show_images);
    let output = output.trim();
    if output.is_empty() {
        return String::new();
    }
    let lines: Vec<&str> = output.split('\n').collect();
    let max_lines = if options.expanded {
        lines.len()
    } else {
        COLLAPSED_LINE_BUDGET
    };
    let display_lines: Vec<&str> = lines.iter().take(max_lines).copied().collect();
    let remaining = lines.len().saturating_sub(max_lines);
    let mut text = format!(
        "\n{}",
        display_lines
            .iter()
            .map(|line| theme.fg(ThemeColor::ToolOutput, line))
            .collect::<Vec<_>>()
            .join("\n")
    );
    if remaining > 0 {
        text += &format!(
            "\n{}",
            overflow_hint(
                remaining,
                if remaining == 1 { "line" } else { "lines" },
                theme
            )
        );
    }
    text
}

fn format_grep_result(
    result: &ToolResult,
    options: ToolRenderResultOptions,
    theme: &Theme,
    show_images: bool,
    cwd: &str,
) -> String {
    if let Some(details) = result
        .details
        .as_ref()
        .filter(|details| is_v1_details(details))
    {
        return format_grouped_result(details, options, theme, cwd);
    }
    format_text_fallback(result, options, theme, show_images)
}

#[derive(Default)]
pub struct GrepRenderers;

impl ToolRenderers for GrepRenderers {
    fn is_built_in(&self) -> bool {
        true
    }
    fn render_call(
        &mut self,
        theme: &Theme,
        context: &ToolRenderContext<'_>,
    ) -> Option<RenderedComponent> {
        let text = format_grep_call(Some(context.args), theme, context.cwd);
        Some(Rc::new(RefCell::new(Text::with_padding(text, 0, 0))))
    }

    fn render_result(
        &mut self,
        result: &ToolResult,
        options: ToolRenderResultOptions,
        theme: &Theme,
        context: &ToolRenderContext<'_>,
    ) -> Option<RenderedComponent> {
        let text = format_grep_result(result, options, theme, context.show_images, context.cwd);
        Some(Rc::new(RefCell::new(Text::with_padding(text, 0, 0))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::ColorMode;
    use serde_json::json;

    fn theme() -> Theme {
        Theme::builtin("dark", ColorMode::Truecolor).expect("builtin dark theme")
    }

    fn details(status: &str, resume: Option<&str>, resumed_after: Option<&str>) -> Value {
        json!({
            "version": 1, "engine": "native", "status": status, "complete": status != "partial",
            "resume": resume, "resumedAfter": resumed_after, "timeoutMs": 30000,
            "cwd": "/tmp/project", "paths": ["/tmp/project"], "matches": [], "fileMatches": [],
            "matchCount": 0, "fileCount": 0, "skip": 0, "nextSkip": null,
            "scan": {"timedOut": status == "partial", "filesSearched": 398, "filesTotal": 1533, "resumeAfter": resume}
        })
    }

    #[test]
    fn incomplete_search_leads_with_incomplete_never_a_no_match_headline() {
        // senpi#7252/#8031: the renderer shows the same first line the model receives.
        let rendered = format_grouped_result(
            &details("partial", Some("logs/0398.jsonl"), None),
            ToolRenderResultOptions::default(),
            &theme(),
            "/tmp/project",
        );
        // Like upstream, the rendered block starts with a blank spacer line.
        let first = rendered.trim().lines().next().unwrap_or_default();
        assert!(
            first.contains(
                "INCOMPLETE (timed out after 30000 ms): searched 398 of 1533 candidate files; continue with resume: \"logs/0398.jsonl\"."
            ),
            "first line: {first:?}"
        );
        assert!(rendered.contains("0 matches in the files searched so far."));
        assert!(!rendered.contains("No matches"));
    }

    #[test]
    fn resumed_complete_search_names_its_cursor() {
        let resumed = details("noMatch", None, Some("0080.txt"));
        assert_eq!(
            no_match_text(&resumed),
            "No matches found after \"0080.txt\""
        );
        assert_eq!(
            no_match_text(&details("noMatch", None, None)),
            "No matches found"
        );
        assert_eq!(incomplete_headline(&resumed), None);
    }

    fn synthetic_grep_result(num_files: usize, matches_per_file: usize) -> ToolResult {
        let mut file_matches = Vec::with_capacity(num_files);
        let mut matches = Vec::with_capacity(num_files * matches_per_file);
        for file_idx in 0..num_files {
            let path = format!("crates/pkg_{:02}/src/mod_{:04}.rs", file_idx % 20, file_idx);
            file_matches.push(json!({
                "path": path,
                "count": matches_per_file,
            }));
            for match_idx in 0..matches_per_file {
                matches.push(json!({
                    "path": path,
                    "line": (match_idx + 1) * 10,
                    "text": format!("let value_{match_idx} = compute_target_symbol({file_idx});"),
                    "isContext": match_idx == 2,
                }));
            }
        }
        ToolResult {
            details: Some(json!({
                "version": 1,
                "engine": "native",
                "status": "complete",
                "complete": true,
                "resume": null,
                "resumedAfter": null,
                "timeoutMs": 30000,
                "cwd": "/tmp/project",
                "paths": ["/tmp/project"],
                "matches": matches,
                "fileMatches": file_matches,
                "matchCount": num_files * matches_per_file,
                "fileCount": num_files,
                "skip": 0,
                "nextSkip": null,
            })),
            ..ToolResult::default()
        }
    }

    /// Exact pre-optimization baseline kept in tests for byte-for-byte parity assertions.
    fn format_grep_result_baseline(
        result: &ToolResult,
        options: ToolRenderResultOptions,
        theme: &Theme,
        show_images: bool,
        cwd: &str,
    ) -> String {
        let details = result.details.clone().unwrap_or(Value::Null);
        if !is_v1_details(&details) {
            return format_text_fallback(result, options, theme, show_images);
        }
        struct BaselineGroup {
            path: String,
            count: Option<u64>,
            rows: Vec<Value>,
        }
        let file_matches = details
            .get("fileMatches")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let matches = details
            .get("matches")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let groups: Vec<BaselineGroup> = if !file_matches.is_empty() {
            file_matches
                .iter()
                .map(|file| {
                    let path = file
                        .get("path")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    BaselineGroup {
                        count: file.get("count").and_then(Value::as_u64),
                        rows: matches
                            .iter()
                            .filter(|row| {
                                row.get("path").and_then(Value::as_str) == Some(path.as_str())
                            })
                            .cloned()
                            .collect(),
                        path,
                    }
                })
                .collect()
        } else {
            let mut groups: Vec<BaselineGroup> = Vec::new();
            for row in &matches {
                let path = row
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                match groups.last_mut() {
                    Some(last) if last.path == path => last.rows.push(row.clone()),
                    _ => groups.push(BaselineGroup {
                        path,
                        count: None,
                        rows: vec![row.clone()],
                    }),
                }
            }
            groups
        };

        let mut lines: Vec<String> = incomplete_headline(&details)
            .map(|headline| theme.fg(ThemeColor::Warning, &headline))
            .into_iter()
            .collect();
        if groups.is_empty() {
            lines.push(theme.fg(ThemeColor::ToolOutput, &no_match_text(&details)));
        } else {
            let mut hidden_groups = 0;
            for (index, group) in groups.iter().enumerate() {
                let rows: Vec<&Value> = if options.expanded {
                    group.rows.iter().collect()
                } else {
                    group
                        .rows
                        .iter()
                        .filter(|row| {
                            !row.get("isContext")
                                .and_then(Value::as_bool)
                                .unwrap_or(false)
                        })
                        .collect()
                };
                let mut block: Vec<String> = Vec::new();
                if !lines.is_empty() {
                    block.push(String::new());
                }
                if rows.is_empty() && group.count.is_some() {
                    block.push(format!(
                        "{}{}",
                        format_file_header(&group.path, theme, cwd),
                        theme.fg(
                            ThemeColor::ToolOutput,
                            &format!(": {}", group.count.unwrap_or(0))
                        )
                    ));
                } else {
                    block.push(format_file_header(&group.path, theme, cwd));
                    for row in rows {
                        block.push(format_match_row(row, theme));
                    }
                }
                if !options.expanded
                    && !lines.is_empty()
                    && lines.len() + block.len() > COLLAPSED_LINE_BUDGET
                {
                    hidden_groups = groups.len() - index;
                    break;
                }
                lines.extend(block);
            }
            if hidden_groups > 0 {
                lines.push(overflow_hint(
                    hidden_groups,
                    if hidden_groups == 1 { "file" } else { "files" },
                    theme,
                ));
            }
        }
        format!("\n{}", lines.join("\n"))
    }

    fn assert_parity(result: &ToolResult, theme: &Theme) {
        for expanded in [false, true] {
            let options = ToolRenderResultOptions {
                expanded,
                is_partial: false,
            };
            let actual = format_grep_result(result, options, theme, false, "/tmp/project");
            let expected =
                format_grep_result_baseline(result, options, theme, false, "/tmp/project");
            assert_eq!(actual, expected, "parity mismatch for expanded={expanded}");
        }
    }

    #[test]
    fn parity_large_1000_files_5000_matches_collapsed_and_expanded() {
        let theme = theme();
        let result = synthetic_grep_result(1000, 5);
        assert_parity(&result, &theme);
    }

    #[test]
    fn parity_empty_file_matches_fallback_grouping_and_truncation() {
        let theme = theme();
        // Non-consecutive repeated paths plus > COLLAPSED_LINE_BUDGET + 1 groups to exercise
        // run-length grouping and exact total_groups overflow accounting.
        let mut matches = Vec::new();
        for group_idx in 0..30 {
            let path = if group_idx % 5 == 0 {
                "src/repeated.rs".to_owned()
            } else {
                format!("src/file_{group_idx:02}.rs")
            };
            matches.push(json!({
                "path": path,
                "line": group_idx * 10 + 1,
                "text": format!("match in group {group_idx}"),
                "isContext": false,
            }));
            matches.push(json!({
                "path": path,
                "line": group_idx * 10 + 2,
                "text": format!("context in group {group_idx}"),
                "isContext": true,
            }));
        }
        let result = ToolResult {
            details: Some(json!({
                "version": 1,
                "matches": matches,
                "fileMatches": [],
            })),
            ..ToolResult::default()
        };
        assert_parity(&result, &theme);
    }

    #[test]
    fn parity_is_context_rows_and_count_only_groups() {
        let theme = theme();
        let result = ToolResult {
            details: Some(json!({
                "version": 1,
                "fileMatches": [
                    {"path": "src/context_only_with_count.rs", "count": 4},
                    {"path": "src/context_only_no_count.rs"},
                    {"path": "src/mixed.rs", "count": 2},
                    {"path": "src/no_rows_with_count.rs", "count": 7},
                ],
                "matches": [
                    {"path": "src/context_only_with_count.rs", "line": 1, "text": "ctx", "isContext": true},
                    {"path": "src/context_only_no_count.rs", "line": 2, "text": "ctx", "isContext": true},
                    {"path": "src/mixed.rs", "line": 10, "text": "before", "isContext": true},
                    {"path": "src/mixed.rs", "line": 11, "text": "hit", "isContext": false},
                    {"path": "src/mixed.rs", "line": 12, "text": "after", "isContext": true},
                ],
            })),
            ..ToolResult::default()
        };
        assert_parity(&result, &theme);
    }

    #[test]
    fn parity_duplicate_and_missing_paths() {
        let theme = theme();
        let with_file_matches = ToolResult {
            details: Some(json!({
                "version": 1,
                "fileMatches": [
                    {"path": "src/dup.rs", "count": 2},
                    {"path": "src/dup.rs", "count": 2},
                    {"count": 1},
                    {"path": "", "count": 1},
                    {"path": "src/missing_in_matches.rs", "count": 3},
                ],
                "matches": [
                    {"path": "src/dup.rs", "line": 1, "text": "first"},
                    {"path": "src/dup.rs", "line": 2, "text": "second"},
                    {"line": 3, "text": "no path field at all"},
                    {"path": "", "line": 4, "text": "explicit empty path"},
                    {"path": "src/unlisted.rs", "line": 5, "text": "not in fileMatches"},
                ],
            })),
            ..ToolResult::default()
        };
        assert_parity(&with_file_matches, &theme);

        // Fallback branch when fileMatches is empty and rows have missing or empty paths.
        let fallback_missing = ToolResult {
            details: Some(json!({
                "version": 1,
                "fileMatches": [],
                "matches": [
                    {"line": 1, "text": "missing path 1"},
                    {"path": "", "line": 2, "text": "empty path merges with missing"},
                    {"path": "src/a.rs", "line": 3, "text": "real path"},
                    {"line": 4, "text": "missing path 2"},
                ],
            })),
            ..ToolResult::default()
        };
        assert_parity(&fallback_missing, &theme);
    }

    #[test]
    fn parity_unicode_paths_and_partial_headline_truncation() {
        let theme = theme();
        let result = ToolResult {
            details: Some(json!({
                "version": 1,
                "status": "partial",
                "timeoutMs": 30000,
                "scan": {
                    "timedOut": true,
                    "filesSearched": 42,
                    "filesTotal": 100,
                    "resumeAfter": "crates/日本語/モジュール.rs",
                },
                "fileMatches": [
                    {"path": "src/한글/파일_🦀.rs", "count": 2},
                    {"path": "crates/日本語/モジュール.rs", "count": 2},
                    {"path": "docs/café/naïve_résumé.md", "count": 1},
                ],
                "matches": [
                    {"path": "src/한글/파일_🦀.rs", "line": 7, "text": "let 인사 = \"안녕\";"},
                    {"path": "src/한글/파일_🦀.rs", "line": 8, "text": "// context", "isContext": true},
                    {"path": "crates/日本語/モジュール.rs", "line": 12, "text": "fn テスト() {}"},
                    {"path": "docs/café/naïve_résumé.md", "line": 3, "text": "über"},
                ],
            })),
            ..ToolResult::default()
        };
        assert_parity(&result, &theme);
    }

    #[test]
    #[ignore]
    fn bench_format_grep_result() {
        use std::hint::black_box;
        use std::time::{Duration, Instant};

        let theme = theme();
        let cases = [
            ("20x5_collapsed", 20usize, 5usize, false),
            ("20x5_expanded", 20usize, 5usize, true),
            ("1000x5_collapsed", 1000usize, 5usize, false),
            ("1000x5_expanded", 1000usize, 5usize, true),
        ];

        for (label, num_files, matches_per_file, expanded) in cases {
            let result = synthetic_grep_result(num_files, matches_per_file);
            let options = ToolRenderResultOptions {
                expanded,
                is_partial: false,
            };
            // Warmup
            black_box(format_grep_result(
                &result,
                options,
                &theme,
                false,
                "/tmp/project",
            ));

            let mut iters: u64 = 0;
            let start = Instant::now();
            while iters < 5 || start.elapsed() < Duration::from_millis(300) {
                let out = format_grep_result(&result, options, &theme, false, "/tmp/project");
                black_box(out.len());
                iters += 1;
            }
            let elapsed = start.elapsed();
            let us_per_op = elapsed.as_secs_f64() * 1_000_000.0 / (iters as f64);
            eprintln!("BENCH {label}: {us_per_op:.2} us/op ({iters} iters in {elapsed:?})");
        }
    }
}
