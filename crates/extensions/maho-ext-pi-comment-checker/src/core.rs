use crate::checker::{
    EditPair, HookInput, HookToolInput, get_apply_patch_metadata_files, get_string,
};
use maho_ext_api::{ToolContent, ToolResultEvent};

#[derive(Debug, PartialEq, Eq)]
pub struct CommentCheckRequest {
    pub source_tool_name: String,
    pub tool_name: String,
    pub file_path: String,
    pub tool_input: HookToolInput,
}

pub fn is_tool_failure_output(text: &str) -> bool {
    let lower = text.trim().to_lowercase();
    lower.starts_with("error")
        || lower.contains("error:")
        || lower.contains("failed to")
        || lower.contains("could not")
}

fn request(
    source: &str,
    tool: &str,
    path: String,
    mut input: HookToolInput,
) -> CommentCheckRequest {
    input.file_path = Some(path.clone());
    CommentCheckRequest {
        source_tool_name: source.to_owned(),
        tool_name: tool.to_owned(),
        file_path: path,
        tool_input: input,
    }
}

#[derive(Clone, Copy)]
enum SupportedEditTool {
    ApplyPatch,
    Write,
    Edit,
    MultiEdit,
}

fn classify_edit_tool(tool_name: &str) -> Option<SupportedEditTool> {
    if tool_name.eq_ignore_ascii_case("apply_patch") {
        Some(SupportedEditTool::ApplyPatch)
    } else if tool_name.eq_ignore_ascii_case("write") {
        Some(SupportedEditTool::Write)
    } else if tool_name.eq_ignore_ascii_case("edit") {
        Some(SupportedEditTool::Edit)
    } else if tool_name.eq_ignore_ascii_case("multiedit")
        || tool_name.eq_ignore_ascii_case("multi_edit")
    {
        Some(SupportedEditTool::MultiEdit)
    } else {
        None
    }
}

pub fn extract_comment_check_requests(event: &ToolResultEvent) -> Vec<CommentCheckRequest> {
    // PERF-DIVERGENCE(pi-comment-checker src/core.ts): upstream joins all text blocks and scans
    // for failure markers before checking the tool name; we short-circuit on `is_error`,
    // unsupported tool names (zero-allocation ASCII case-insensitive match against the 5
    // supported edit tools), and non-object inputs before touching `event.content`. Return values
    // are identical because every other tool name, error event, or non-object input always returns
    // an empty Vec.
    if event.is_error {
        return Vec::new();
    }
    let Some(kind) = classify_edit_tool(&event.tool_name) else {
        return Vec::new();
    };
    let Some(input) = event.input.as_object() else {
        return Vec::new();
    };
    let text = event
        .content
        .iter()
        .filter_map(|block| match block {
            ToolContent::Text { text, .. } => Some(text.as_str()),
            ToolContent::Image { .. } => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    if is_tool_failure_output(&text) {
        return Vec::new();
    }
    if matches!(kind, SupportedEditTool::ApplyPatch) {
        let metadata = event
            .details
            .as_ref()
            .map(get_apply_patch_metadata_files)
            .unwrap_or_default();
        let mut requests = Vec::new();
        for file in metadata {
            if file.r#type.as_deref() == Some("delete") {
                continue;
            }
            let path = file.move_path.unwrap_or(file.file_path);
            let tool = if file.before.is_empty() {
                "Write"
            } else {
                "Edit"
            };
            let input = if tool == "Write" {
                HookToolInput {
                    content: Some(file.after),
                    ..Default::default()
                }
            } else {
                HookToolInput {
                    old_string: Some(file.before),
                    new_string: Some(file.after),
                    ..Default::default()
                }
            };
            requests.push(request(&event.tool_name, tool, path, input));
        }
        if !requests.is_empty() {
            return requests;
        }
        let Some(patch) = get_string(input, &["input", "patch"]).filter(|patch| !patch.is_empty())
        else {
            return requests;
        };
        return parse_patch_requests(&patch, &event.tool_name);
    }
    let Some(path) =
        get_string(input, &["filePath", "file_path", "path"]).filter(|path| !path.is_empty())
    else {
        return Vec::new();
    };
    let (tool, value) = match kind {
        SupportedEditTool::Write => {
            let Some(content) = get_string(input, &["content"]) else {
                return Vec::new();
            };
            (
                "Write",
                HookToolInput {
                    content: Some(content),
                    ..Default::default()
                },
            )
        }
        SupportedEditTool::Edit => {
            let old_string = get_string(input, &["oldString", "old_string"]);
            let new_string = get_string(input, &["newString", "new_string"]);
            if old_string.is_none() && new_string.is_none() {
                return Vec::new();
            }
            (
                "Edit",
                HookToolInput {
                    old_string,
                    new_string,
                    ..Default::default()
                },
            )
        }
        SupportedEditTool::MultiEdit => {
            let edits: Vec<_> = input
                .get("edits")
                .and_then(|value| value.as_array())
                .into_iter()
                .flatten()
                .filter_map(|item| {
                    let item = item.as_object()?;
                    Some(EditPair {
                        old_string: get_string(item, &["oldString", "old_string"])?,
                        new_string: get_string(item, &["newString", "new_string"])?,
                    })
                })
                .collect();
            if edits.is_empty() {
                return Vec::new();
            }
            (
                "MultiEdit",
                HookToolInput {
                    edits: Some(edits),
                    ..Default::default()
                },
            )
        }
        SupportedEditTool::ApplyPatch => unreachable!(),
    };
    vec![request(&event.tool_name, tool, path, value)]
}

pub fn parse_patch_requests(patch: &str, source: &str) -> Vec<CommentCheckRequest> {
    struct Accumulator {
        tool: &'static str,
        path: String,
        old: Vec<String>,
        new: Vec<String>,
    }
    fn flush(current: Option<Accumulator>, source: &str, requests: &mut Vec<CommentCheckRequest>) {
        let Some(current) = current else {
            return;
        };
        if current.new.is_empty() || current.tool == "Delete" {
            return;
        }
        let new = format!("{}\n", current.new.join("\n"));
        let old = if current.old.is_empty() {
            String::new()
        } else {
            format!("{}\n", current.old.join("\n"))
        };
        let input = if current.tool == "Write" {
            HookToolInput {
                content: Some(new),
                ..Default::default()
            }
        } else {
            HookToolInput {
                old_string: Some(old),
                new_string: Some(new),
                ..Default::default()
            }
        };
        requests.push(request(source, current.tool, current.path, input));
    }
    let mut current: Option<Accumulator> = None;
    let mut requests = Vec::new();
    for line in patch
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
    {
        if line == "*** Begin Patch" || line == "*** End Patch" {
            continue;
        }
        if let Some((tool, path)) = [
            ("*** Add File: ", "Write"),
            ("*** Update File: ", "Edit"),
            ("*** Delete File: ", "Delete"),
        ]
        .into_iter()
        .find_map(|(prefix, tool)| line.strip_prefix(prefix).map(|path| (tool, path)))
        {
            flush(current.take(), source, &mut requests);
            current = Some(Accumulator {
                tool,
                path: path.trim().to_owned(),
                old: Vec::new(),
                new: Vec::new(),
            });
            continue;
        }
        let Some(acc) = current.as_mut() else {
            continue;
        };
        if let Some(path) = line.strip_prefix("*** Move to: ") {
            if acc.tool == "Edit" {
                acc.path = path.trim().to_owned();
            }
            continue;
        }
        if line.starts_with("@@") {
            continue;
        }
        if acc.tool != "Delete" {
            if let Some(value) = line.strip_prefix('+') {
                acc.new.push(value.to_owned());
            }
            if acc.tool == "Edit"
                && let Some(value) = line.strip_prefix('-')
            {
                acc.old.push(value.to_owned());
            }
        }
    }
    flush(current, source, &mut requests);
    requests
}

pub fn to_hook_input(request: &CommentCheckRequest, session_id: &str, cwd: &str) -> HookInput {
    HookInput {
        session_id: session_id.to_owned(),
        tool_name: request.tool_name.clone(),
        transcript_path: String::new(),
        cwd: cwd.to_owned(),
        hook_event_name: "PostToolUse".to_owned(),
        tool_input: request.tool_input.clone(),
        tool_response: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn event(tool: &str, input: serde_json::Value) -> ToolResultEvent {
        ToolResultEvent {
            tool_call_id: "call".into(),
            tool_name: tool.into(),
            input,
            content: Vec::new(),
            details: None,
            is_error: false,
            usage: None,
        }
    }
    #[test]
    fn write_when_content_present() {
        let result = extract_comment_check_requests(&event(
            "write",
            json!({"filePath":"a.ts","content":"x"}),
        ));
        assert_eq!(result[0].tool_name, "Write");
        assert_eq!(result[0].tool_input.content.as_deref(), Some("x"));
    }
    #[test]
    fn edit_when_strings_present() {
        let result = extract_comment_check_requests(&event(
            "edit",
            json!({"path":"a.ts","old_string":"x","new_string":"y"}),
        ));
        assert_eq!(result[0].tool_input.new_string.as_deref(), Some("y"));
    }
    #[test]
    fn multiedit_when_aliases_present() {
        let result = extract_comment_check_requests(&event(
            "multi_edit",
            json!({"path":"a.ts","edits":[{"oldString":"x","newString":"y"}]}),
        ));
        assert_eq!(result[0].tool_name, "MultiEdit");
    }
    #[test]
    fn ignored_when_tool_error() {
        let mut value = event("write", json!({"path":"a.ts","content":"x"}));
        value.is_error = true;
        assert!(extract_comment_check_requests(&value).is_empty());
    }
    #[test]
    fn ignored_when_failure_text() {
        let mut value = event("write", json!({"path":"a.ts","content":"x"}));
        value.content.push(ToolContent::text("Failed to write"));
        assert!(extract_comment_check_requests(&value).is_empty());
    }
    #[test]
    fn ignored_when_unknown_tool() {
        assert!(extract_comment_check_requests(&event("bash", json!({"path":"a.ts"}))).is_empty());
    }
    #[test]
    fn ignored_when_missing_path() {
        assert!(extract_comment_check_requests(&event("write", json!({"content":"x"}))).is_empty());
    }
    #[test]
    fn failure_when_error_prefix() {
        assert!(is_tool_failure_output(" ERROR invalid "));
    }
    #[test]
    fn failure_when_embedded_error() {
        assert!(is_tool_failure_output("write error: denied"));
    }
    #[test]
    fn success_when_normal_output() {
        assert!(!is_tool_failure_output("wrote file"));
    }
    #[test]
    fn edit_when_patch_only_adds_lines() {
        let requests = parse_patch_requests("*** Update File: a.ts\n@@\n+x", "apply_patch");
        assert_eq!(requests[0].tool_name, "Edit");
        assert_eq!(requests[0].tool_input.old_string.as_deref(), Some(""));
    }
    #[test]
    fn write_when_patch_adds_file() {
        let requests = parse_patch_requests("*** Add File: a.ts\n+x", "apply_patch");
        assert_eq!(requests[0].tool_input.content.as_deref(), Some("x\n"));
    }
    #[test]
    fn moved_when_patch_updates_file() {
        let requests = parse_patch_requests(
            "*** Update File: a.ts\n*** Move to: b.ts\n-x\n+y",
            "apply_patch",
        );
        assert_eq!(requests[0].file_path, "b.ts");
    }
    #[test]
    fn ignored_when_patch_deletes_file() {
        assert!(parse_patch_requests("*** Delete File: a.ts", "apply_patch").is_empty());
    }
    #[test]
    fn hook_when_request_present() {
        let requests =
            extract_comment_check_requests(&event("write", json!({"path":"a.ts","content":"x"})));
        let input = to_hook_input(&requests[0], "session", "/work");
        assert_eq!(input.session_id, "session");
        assert_eq!(input.hook_event_name, "PostToolUse");
        assert_eq!(input.tool_response, None);
    }
    #[test]
    fn patch_metadata_uses_full_files_and_move_path() {
        let mut value = event(
            "apply_patch",
            json!({"input":"*** Begin Patch\n*** End Patch"}),
        );
        value.details = Some(
            json!({"files":[{"filePath":"added.ts","before":"","after":"added\n","type":"add"},{"filePath":"old.ts","movePath":"new.ts","before":"before\n","after":"after\n","type":"update"},{"filePath":"deleted.ts","before":"deleted","after":"","type":"delete"}]}),
        );
        let requests = extract_comment_check_requests(&value);
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].tool_name, "Write");
        assert_eq!(requests[0].tool_input.content.as_deref(), Some("added\n"));
        assert_eq!(requests[1].file_path, "new.ts");
        assert_eq!(
            requests[1].tool_input.old_string.as_deref(),
            Some("before\n")
        );
        assert_eq!(
            requests[1].tool_input.new_string.as_deref(),
            Some("after\n")
        );
    }

    fn extract_comment_check_requests_baseline(
        event: &ToolResultEvent,
    ) -> Vec<CommentCheckRequest> {
        let text = event
            .content
            .iter()
            .filter_map(|block| match block {
                ToolContent::Text { text, .. } => Some(text.as_str()),
                ToolContent::Image { .. } => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        if event.is_error || is_tool_failure_output(&text) {
            return Vec::new();
        }
        let Some(input) = event.input.as_object() else {
            return Vec::new();
        };
        let name = event.tool_name.to_lowercase();
        if name == "apply_patch" {
            let metadata = event
                .details
                .as_ref()
                .map(get_apply_patch_metadata_files)
                .unwrap_or_default();
            let mut requests = Vec::new();
            for file in metadata {
                if file.r#type.as_deref() == Some("delete") {
                    continue;
                }
                let path = file.move_path.unwrap_or(file.file_path);
                let tool = if file.before.is_empty() {
                    "Write"
                } else {
                    "Edit"
                };
                let input = if tool == "Write" {
                    HookToolInput {
                        content: Some(file.after),
                        ..Default::default()
                    }
                } else {
                    HookToolInput {
                        old_string: Some(file.before),
                        new_string: Some(file.after),
                        ..Default::default()
                    }
                };
                requests.push(request(&event.tool_name, tool, path, input));
            }
            if !requests.is_empty() {
                return requests;
            }
            let Some(patch) =
                get_string(input, &["input", "patch"]).filter(|patch| !patch.is_empty())
            else {
                return requests;
            };
            return parse_patch_requests(&patch, &event.tool_name);
        }
        let Some(path) =
            get_string(input, &["filePath", "file_path", "path"]).filter(|path| !path.is_empty())
        else {
            return Vec::new();
        };
        let (tool, value) = match name.as_str() {
            "write" => {
                let Some(content) = get_string(input, &["content"]) else {
                    return Vec::new();
                };
                (
                    "Write",
                    HookToolInput {
                        content: Some(content),
                        ..Default::default()
                    },
                )
            }
            "edit" => {
                let old_string = get_string(input, &["oldString", "old_string"]);
                let new_string = get_string(input, &["newString", "new_string"]);
                if old_string.is_none() && new_string.is_none() {
                    return Vec::new();
                }
                (
                    "Edit",
                    HookToolInput {
                        old_string,
                        new_string,
                        ..Default::default()
                    },
                )
            }
            "multiedit" | "multi_edit" => {
                let edits: Vec<_> = input
                    .get("edits")
                    .and_then(|value| value.as_array())
                    .into_iter()
                    .flatten()
                    .filter_map(|item| {
                        let item = item.as_object()?;
                        Some(EditPair {
                            old_string: get_string(item, &["oldString", "old_string"])?,
                            new_string: get_string(item, &["newString", "new_string"])?,
                        })
                    })
                    .collect();
                if edits.is_empty() {
                    return Vec::new();
                }
                (
                    "MultiEdit",
                    HookToolInput {
                        edits: Some(edits),
                        ..Default::default()
                    },
                )
            }
            _ => return Vec::new(),
        };
        vec![request(&event.tool_name, tool, path, value)]
    }

    #[test]
    fn parity_non_edit_and_mcp_tools_match_baseline() {
        let tool_names = [
            "read",
            "READ",
            "bash",
            "grep",
            "glob",
            "ls",
            "write_file",
            "edit_file",
            "apply-patch",
            "mcp__fs__write",
            "mcp__server__edit",
            "mcp__tools__multi_edit",
            "mcp__patch__apply_patch",
            "",
            " write",
            "write ",
        ];
        for tool in tool_names {
            for is_error in [false, true] {
                for input in [
                    json!({"filePath": "a.ts", "content": "x", "old_string": "a", "new_string": "b"}),
                    json!(null),
                    json!("not-an-object"),
                ] {
                    let mut ev = event(tool, input);
                    ev.is_error = is_error;
                    ev.content.push(ToolContent::text("ok output"));
                    ev.content.push(ToolContent::text("error: something"));
                    let actual = extract_comment_check_requests(&ev);
                    let expected = extract_comment_check_requests_baseline(&ev);
                    assert_eq!(actual, expected, "mismatch for tool={tool:?}");
                    assert!(actual.is_empty(), "expected empty for tool={tool:?}");
                }
            }
        }
    }

    #[test]
    fn parity_edit_tools_case_aliases_and_errors_match_baseline() {
        let cases: Vec<ToolResultEvent> = vec![
            event(
                "Write",
                json!({"filePath": "a.ts", "content": "let x = 1;"}),
            ),
            event("WRITE", json!({"path": "b.ts", "content": "let y = 2;"})),
            event(
                "Edit",
                json!({"file_path": "c.ts", "oldString": "a", "newString": "b"}),
            ),
            event(
                "EDIT",
                json!({"path": "d.ts", "old_string": "a", "new_string": "b"}),
            ),
            event(
                "MultiEdit",
                json!({"path": "e.ts", "edits": [{"oldString": "a", "newString": "b"}]}),
            ),
            event(
                "MULTI_EDIT",
                json!({"path": "f.ts", "edits": [{"old_string": "a", "new_string": "b"}]}),
            ),
            event(
                "Apply_Patch",
                json!({"patch": "*** Begin Patch\n*** Add File: g.ts\n+hello\n*** End Patch"}),
            ),
            event(
                "APPLY_PATCH",
                json!({"input": "*** Begin Patch\n*** Update File: h.ts\n-a\n+b\n*** End Patch"}),
            ),
            event("write", json!(["not", "an", "object"])),
            event("write", json!({"content": "missing path"})),
            event("edit", json!({"path": "a.ts"})),
            event("multi_edit", json!({"path": "a.ts", "edits": []})),
        ];
        let failure_texts = [
            "ok",
            " ERROR invalid ",
            "write error: denied",
            "Failed to write file",
            "Could not open target",
        ];
        for base in cases {
            for is_error in [false, true] {
                for text in failure_texts {
                    let mut ev = ToolResultEvent {
                        tool_call_id: base.tool_call_id.clone(),
                        tool_name: base.tool_name.clone(),
                        input: base.input.clone(),
                        content: vec![ToolContent::text(text)],
                        details: base.details.clone(),
                        is_error,
                        usage: None,
                    };
                    let actual = extract_comment_check_requests(&ev);
                    let expected = extract_comment_check_requests_baseline(&ev);
                    assert_eq!(
                        actual, expected,
                        "mismatch for tool={} is_error={is_error} text={text:?}",
                        ev.tool_name
                    );
                    // Also check multi-block text with failure in second block
                    ev.content = vec![ToolContent::text("ok"), ToolContent::text(text)];
                    let actual2 = extract_comment_check_requests(&ev);
                    let expected2 = extract_comment_check_requests_baseline(&ev);
                    assert_eq!(actual2, expected2);
                }
            }
        }
    }

    #[test]
    fn parity_unicode_non_ascii_tool_names_match_baseline() {
        for tool in [
            "wr\u{0130}te",
            "ed\u{0131}t",
            "writ\u{00e9}",
            "apply_patch\u{200b}",
        ] {
            let ev = event(tool, json!({"path": "a.ts", "content": "x"}));
            assert_eq!(
                extract_comment_check_requests(&ev),
                extract_comment_check_requests_baseline(&ev)
            );
        }
    }

    #[test]
    #[ignore]
    fn bench_extract_comment_check_requests_non_edit_fastpath() {
        use std::hint::black_box;
        use std::time::Instant;

        fn make_non_edit_event(tool: &str, payload_bytes: usize) -> ToolResultEvent {
            let line = "fn sample_line() -> usize { 42 } // ordinary output without errors\n";
            let repeats = (payload_bytes / line.len()).max(1);
            let body = line.repeat(repeats);
            ToolResultEvent {
                tool_call_id: "call".into(),
                tool_name: tool.into(),
                input: json!({"path": "src/lib.rs"}),
                content: vec![ToolContent::text(body)],
                details: None,
                is_error: false,
                usage: None,
            }
        }

        let cases: &[(&str, usize, Vec<ToolResultEvent>)] = &[
            (
                "normal_500x_read_8kb",
                500,
                vec![make_non_edit_event("read", 8 * 1024)],
            ),
            (
                "bad_2000x_read_bash_64kb",
                2_000,
                vec![
                    make_non_edit_event("read", 64 * 1024),
                    make_non_edit_event("bash", 64 * 1024),
                ],
            ),
            (
                "huge_2000x_grep_bash_256kb",
                2_000,
                vec![
                    make_non_edit_event("grep", 256 * 1024),
                    make_non_edit_event("bash", 256 * 1024),
                ],
            ),
            (
                "huge_2000x_mcp_256kb",
                2_000,
                vec![make_non_edit_event("mcp__fs__read_file", 256 * 1024)],
            ),
        ];

        for (label, iters, events) in cases {
            for i in 0..16 {
                black_box(extract_comment_check_requests_baseline(black_box(
                    &events[i % events.len()],
                )));
                black_box(extract_comment_check_requests(black_box(
                    &events[i % events.len()],
                )));
            }

            let start_before = Instant::now();
            let mut before_total = 0usize;
            for i in 0..*iters {
                before_total +=
                    extract_comment_check_requests_baseline(black_box(&events[i % events.len()]))
                        .len();
            }
            let before_ms = start_before.elapsed().as_secs_f64() * 1_000.0;

            let start_after = Instant::now();
            let mut after_total = 0usize;
            for i in 0..*iters {
                after_total +=
                    extract_comment_check_requests(black_box(&events[i % events.len()])).len();
            }
            let after_ms = start_after.elapsed().as_secs_f64() * 1_000.0;

            assert_eq!(before_total, 0);
            assert_eq!(after_total, 0);
            let speedup = before_ms / after_ms.max(1e-9);
            eprintln!(
                "BENCH {label}: before={before_ms:.4} ms after={after_ms:.4} ms speedup={speedup:.1}x ({iters} iters)"
            );
        }
    }
}
