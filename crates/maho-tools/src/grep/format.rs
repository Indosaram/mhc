use super::index::GrepToolDetails;
use crate::{definition::ToolContent, model_only_text::model_only_text};
use serde_json::Value;
pub fn display_path(path: &str) -> String {
    if path.chars().any(|c| c <= '\u{1f}' || c == '\u{7f}') {
        serde_json::Value::String(path.into()).to_string()
    } else {
        path.into()
    }
}
/// `Math.round`: halves round toward +infinity, unlike Rust's `{:.0}` (half to even).
fn js_round(value: f64) -> f64 {
    (value + 0.5).floor()
}
/// The first line of an incomplete search (status "partial"): why it stopped short, how much of the ordered walk it
/// covered, and how to continue. None for a complete search. Reads the details JSON so the interactive renderer shares
/// it, and tolerates details recorded before these fields existed.
pub fn incomplete_headline(details: &Value) -> Option<String> {
    if details["status"] != "partial" {
        return None;
    }
    let scan = &details["scan"];
    let mut why = Vec::new();
    if scan["timedOut"] == true {
        why.push(match details["timeoutMs"].as_u64() {
            Some(ms) => format!("timed out after {ms} ms"),
            None => "timed out".into(),
        });
    }
    let covered = match scan["filesTotal"].as_u64() {
        Some(total) => format!(
            "searched {} of {total} candidate files",
            scan["filesSearched"]
        ),
        None => format!(
            "searched {} files before the file walk finished (total unknown)",
            scan["filesSearched"]
        ),
    };
    let unread = unread_files(details);
    let next = match details["resume"].as_str() {
        Some(resume) => format!("continue with resume: {}", json_string(resume)),
        None if unread > 0 => {
            format!("grep the {unread} file(s) listed without lines directly to read them")
        }
        None if scan["timedOut"] == true => {
            "raise timeoutMs or narrow path/glob to cover the rest".into()
        }
        None => "read those files directly to see the content that was not searched".into(),
    };
    Some(format!(
        "INCOMPLETE ({}): {covered}; {next}.",
        why.join("; ")
    ))
}

/// Matching files whose lines the timed-out second phase never read; listed by path with no count.
fn unread_files(details: &Value) -> usize {
    if details["matchCount"].is_null() {
        return 0;
    }
    details["fileMatches"].as_array().map_or(0, |files| {
        files.iter().filter(|file| file["count"].is_null()).count()
    })
}

/// `JSON.stringify` of a string.
fn json_string(value: &str) -> String {
    serde_json::Value::String(value.into()).to_string()
}

pub fn format_grep_content(result: &GrepToolDetails) -> Vec<ToolContent> {
    let headline = serde_json::to_value(result)
        .ok()
        .and_then(|details| incomplete_headline(&details));
    let mut blocks: Vec<String> = headline.iter().cloned().collect();
    if !result.matches.is_empty() {
        for file in &result.file_matches {
            let mut lines = vec![display_path(&file.path)];
            lines.extend(
                result
                    .matches
                    .iter()
                    .filter(|m| m.path == file.path)
                    .map(|r| {
                        format!(
                            "{}{} {}",
                            r.line,
                            if r.is_context { '-' } else { ':' },
                            r.text
                        )
                    }),
            );
            blocks.push(lines.join("\n"));
        }
    } else if result.file_count > 0 {
        blocks.push(
            result
                .file_matches
                .iter()
                .map(|f| match f.count {
                    Some(n) => format!("{}: {n}", display_path(&f.path)),
                    None => display_path(&f.path),
                })
                .collect::<Vec<_>>()
                .join("\n"),
        );
    } else if headline.is_some() {
        blocks.push("0 matches in the files searched so far.".into());
    } else if result.status == "pageEnd" {
        blocks.push(format!("No more results (skip={})", result.skip));
    } else if let Some(cursor) = &result.resumed_after {
        blocks.push(format!("No matches found after {}", json_string(cursor)));
    } else {
        blocks.push("No matches found".into());
    }
    let scan = &result.scan;
    let mut notes = Vec::new();
    if let Some(n) = scan["skippedBinary"].as_u64().filter(|n| *n > 0) {
        notes.push(format!("Skipped {n} binary file(s)."));
    }
    if let Some(paths) = scan["missingPaths"].as_array().filter(|v| !v.is_empty()) {
        notes.push(format!(
            "Skipped missing path(s): {}",
            paths
                .iter()
                .filter_map(|p| p.as_str())
                .map(display_path)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if scan["regexEngine"] == "pcre2" {
        notes.push("Regex unsupported by the native engine; matched with ripgrep --pcre2.".into());
    }
    match scan["patternKind"].as_str() {
        Some("literal") => notes.push(format!(
            "Pattern searched literally: {}",
            scan["effectivePattern"].as_str().unwrap_or_default()
        )),
        Some("sanitized") => notes.push(format!(
            "Pattern sanitized: {}",
            scan["effectivePattern"].as_str().unwrap_or_default()
        )),
        _ => {}
    }
    let incomplete = if headline.is_some() {
        format!(
            " complete=false total={} resume={}",
            scan["filesTotal"]
                .as_u64()
                .map_or("unknown".into(), |n| n.to_string()),
            result.resume.as_deref().map_or("none".into(), json_string)
        )
    } else {
        String::new()
    };
    let footer = format!(
        "[grep: matches={} files={} searched={} elapsedMs={} engine={} nextSkip={}{incomplete}]",
        result.match_count.map_or("n/a".into(), |n| n.to_string()),
        result.file_count,
        scan["filesSearched"],
        js_round(scan["elapsedMs"].as_f64().unwrap_or(0.0)).max(0.0),
        result.engine,
        result.next_skip.map_or("none".into(), |n| n.to_string())
    );
    vec![
        ToolContent::text(format!(
            "{}\n{}",
            blocks.join("\n\n"),
            if notes.is_empty() {
                String::new()
            } else {
                format!("\n{}", notes.join("\n"))
            }
        )),
        model_only_text(footer),
    ]
}

#[cfg(test)]
mod tests {
    use super::{format_grep_content, js_round};
    use crate::{
        definition::ToolContent,
        grep::index::{FileMatch, GrepToolDetails},
    };
    use serde_json::json;

    fn incomplete(resume: Option<&str>, file_matches: Vec<FileMatch>) -> GrepToolDetails {
        GrepToolDetails {
            version: 1,
            engine: "native".into(),
            status: "partial".into(),
            complete: false,
            resume: resume.map(Into::into),
            resumed_after: None,
            timeout_ms: 30000,
            cwd: "/tmp/project".into(),
            paths: vec!["/tmp/project".into()],
            matches: Vec::new(),
            match_count: Some(0),
            file_count: file_matches.len(),
            file_matches,
            skip: 0,
            next_skip: None,
            file_limit_reached: false,
            per_file_limit_reached: false,
            total_limit_reached: false,
            scan: json!({"counts":{"matches":0,"files":0,"exact":false},"filesSearched":398,"filesTotal":1533,
                "resumeAfter":resume,"limitReached":false,"perFileLimitReached":false,"skippedBinary":0,
                "missingPaths":[],"warnings":[],"timedOut":true,"elapsedMs":5.0,"effectivePattern":"needle",
                "patternKind":"regex","regexEngine":"rust"}),
            lines_truncated: false,
        }
    }

    fn texts(details: &GrepToolDetails) -> Vec<String> {
        format_grep_content(details)
            .into_iter()
            .map(|part| match part {
                ToolContent::Text { text, .. } => text,
                ToolContent::Image { .. } => panic!("text content"),
            })
            .collect()
    }

    #[test]
    fn incomplete_search_leads_with_incomplete_and_a_resume_cursor() {
        // senpi#7252/#8031: a timed-out search is never a no-match answer.
        let texts = texts(&incomplete(Some("logs/0398.jsonl"), Vec::new()));
        assert_eq!(
            texts[0].split('\n').next(),
            Some(
                "INCOMPLETE (timed out after 30000 ms): searched 398 of 1533 candidate files; continue with resume: \"logs/0398.jsonl\"."
            )
        );
        assert!(!texts[0].contains("No matches"));
        assert!(texts[0].contains("\n\n0 matches in the files searched so far.\n"));
        assert_eq!(
            texts[1],
            "[grep: matches=0 files=0 searched=398 elapsedMs=5 engine=native nextSkip=none complete=false total=1533 resume=\"logs/0398.jsonl\"]"
        );
    }

    #[test]
    fn unread_files_are_listed_by_path_when_there_is_no_cursor() {
        let mut details = incomplete(
            None,
            vec![FileMatch {
                path: "0072.txt".into(),
                count: None,
            }],
        );
        details.scan["filesSearched"] = json!(100);
        details.scan["filesTotal"] = json!(100);
        let texts = texts(&details);
        assert_eq!(
            texts[0],
            "INCOMPLETE (timed out after 30000 ms): searched 100 of 100 candidate files; grep the 1 file(s) listed without lines directly to read them.\n\n0072.txt\n"
        );
        details.file_matches.clear();
        details.file_count = 0;
        details.scan["filesTotal"] = serde_json::Value::Null;
        assert_eq!(
            texts_first_line(&details),
            "INCOMPLETE (timed out after 30000 ms): searched 100 files before the file walk finished (total unknown); raise timeoutMs or narrow path/glob to cover the rest."
        );
    }

    fn texts_first_line(details: &GrepToolDetails) -> String {
        texts(details)[0]
            .split('\n')
            .next()
            .unwrap_or_default()
            .to_owned()
    }

    #[test]
    fn complete_search_keeps_its_no_match_output() {
        let mut details = incomplete(None, Vec::new());
        details.status = "noMatch".into();
        details.complete = true;
        details.scan["timedOut"] = json!(false);
        let texts = texts(&details);
        assert_eq!(texts[0], "No matches found\n");
        assert!(!texts[1].contains("complete=false"));
    }
    #[test]
    fn elapsed_rounds_halves_up_like_math_round() {
        assert_eq!(js_round(2.5), 3.0);
        assert_eq!(js_round(3.5), 4.0);
        assert_eq!(js_round(2.4), 2.0);
        assert_eq!(js_round(-0.5), 0.0);
    }
}
