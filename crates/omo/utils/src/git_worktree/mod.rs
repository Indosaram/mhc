//! Git porcelain/numstat parsing, diff stat collection and change summaries.

use std::collections::HashMap;
use std::path::Path;
use std::process::{Command, Stdio};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitFileStatus {
    Modified,
    Added,
    Deleted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitFileStat {
    pub path: String,
    pub added: u64,
    pub removed: u64,
    pub status: GitFileStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedGitStatusPorcelainLine {
    pub file_path: String,
    pub status: GitFileStatus,
}

fn status_for_token(token: &str) -> GitFileStatus {
    match token {
        "A" | "??" => GitFileStatus::Added,
        "D" => GitFileStatus::Deleted,
        _ => GitFileStatus::Modified,
    }
}

pub fn parse_git_status_porcelain_line(line: &str) -> Option<ParsedGitStatusPorcelainLine> {
    if line.is_empty() {
        return None;
    }
    let token = line.get(..2).unwrap_or(line).trim();
    let raw_path = line.get(3..).unwrap_or_default();
    let file_path = match token {
        "R" | "C" => raw_path
            .rfind(" -> ")
            .map_or(raw_path, |index| &raw_path[index + 4..]),
        _ => raw_path,
    };
    if file_path.is_empty() {
        return None;
    }
    Some(ParsedGitStatusPorcelainLine {
        file_path: file_path.to_string(),
        status: status_for_token(token),
    })
}

pub fn parse_git_status_porcelain(output: &str) -> HashMap<String, GitFileStatus> {
    output
        .split('\n')
        .filter_map(parse_git_status_porcelain_line)
        .map(|parsed| (parsed.file_path, parsed.status))
        .collect()
}

/// Parses `git status --porcelain -z` output. Records are NUL-terminated and paths are never
/// quoted. A rename/copy record carries the source path as an extra field after the record, and
/// that field is skipped. A copy destination is always `Added`, because `git diff -M` (no `-C`)
/// reports it as a plain new file with full line counts.
pub fn parse_git_status_porcelain_z(output: &str) -> HashMap<String, GitFileStatus> {
    let mut map = HashMap::new();
    if output.is_empty() {
        return map;
    }
    let fields: Vec<&str> = output.split('\0').collect();
    let mut index = 0;
    while let Some(record) = fields.get(index) {
        index += 1;
        if record.chars().count() < 4 {
            continue;
        }
        let (Some(status_code), Some(path)) = (record.get(..2), record.get(3..)) else {
            continue;
        };
        let status = if status_code.contains('C') {
            GitFileStatus::Added
        } else {
            status_for_token(status_code.trim())
        };
        map.insert(path.to_string(), status);
        if status_code.contains('R') || status_code.contains('C') {
            index += 1;
        }
    }
    map
}

/// Parses `git diff --numstat -z` output. Entries are NUL-terminated and paths are never quoted.
/// A rename/copy entry has an empty path field followed by the source and the destination
/// (`1\t2\t\0old\0new\0`) and is reported once, under the destination.
pub fn parse_git_diff_numstat_z(
    output: &str,
    status_map: &HashMap<String, GitFileStatus>,
) -> Vec<GitFileStat> {
    if output.is_empty() {
        return Vec::new();
    }
    let fields: Vec<&str> = output.split('\0').collect();
    let mut stats = Vec::new();
    let mut index = 0;
    while let Some(field) = fields.get(index) {
        index += 1;
        let Some(first_tab) = field.find('\t') else {
            continue;
        };
        let Some(second_offset) = field[first_tab + 1..].find('\t') else {
            continue;
        };
        let second_tab = first_tab + 1 + second_offset;
        let mut path = &field[second_tab + 1..];
        if path.is_empty() {
            // A rename/copy entry is `counts\t\0source\0destination\0`: read the destination and
            // skip both extra fields, so a tab inside either path is never re-parsed as a record.
            path = fields.get(index + 1).copied().unwrap_or_default();
            index += 2;
        }
        if path.is_empty() {
            continue;
        }
        stats.push(GitFileStat {
            path: path.to_string(),
            added: parse_count(&field[..first_tab]),
            removed: parse_count(&field[first_tab + 1..second_tab]),
            status: status_map
                .get(path)
                .copied()
                .unwrap_or(GitFileStatus::Modified),
        });
    }
    stats
}

fn parse_count(text: &str) -> u64 {
    if text == "-" {
        return 0;
    }
    let digits: String = text
        .trim_start()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().unwrap_or(0)
}

pub fn parse_git_diff_numstat(
    output: &str,
    status_map: &HashMap<String, GitFileStatus>,
) -> Vec<GitFileStat> {
    output
        .split('\n')
        .filter_map(|line| {
            let mut parts = line.split('\t');
            let (added, removed, path) = (parts.next()?, parts.next()?, parts.next()?);
            Some(GitFileStat {
                path: path.to_string(),
                added: parse_count(added),
                removed: parse_count(removed),
                status: status_map
                    .get(path)
                    .copied()
                    .unwrap_or(GitFileStatus::Modified),
            })
        })
        .collect()
}

fn git_output(directory: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(directory)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Numstat for tracked changes plus line counts for untracked files; empty on any git failure.
/// Arguments are passed as an argv array, so the directory never reaches a shell. Output is
/// NUL-delimited (`-z`) so paths with newlines, tabs or quotes survive unquoted and a rename is
/// reported once under its destination.
pub fn collect_git_diff_stats(directory: impl AsRef<Path>) -> Vec<GitFileStat> {
    let directory = directory.as_ref();
    let (Some(diff), Some(status), Some(untracked)) = (
        git_output(directory, &["diff", "--numstat", "-z", "-M", "HEAD"]),
        git_output(
            directory,
            &[
                "status",
                "--porcelain",
                "-z",
                "--find-renames",
                "--untracked-files=all",
            ],
        ),
        git_output(
            directory,
            &["ls-files", "-z", "--others", "--exclude-standard"],
        ),
    ) else {
        return Vec::new();
    };
    let mut combined = diff;
    for path in untracked.split('\0').filter(|path| !path.is_empty()) {
        // Upstream reads with a `utf-8` encoding, which replaces invalid bytes instead of
        // failing, so a binary untracked file still reports its newline count.
        let lines = std::fs::read(directory.join(path)).map_or(0, |bytes| {
            let content = String::from_utf8_lossy(&bytes);
            content.split('\n').count() - usize::from(content.ends_with('\n'))
        });
        combined.push_str(&format!("{lines}\t0\t{path}\0"));
    }
    if combined.is_empty() {
        return Vec::new();
    }
    parse_git_diff_numstat_z(&combined, &parse_git_status_porcelain_z(&status))
}

pub fn format_file_changes(stats: &[GitFileStat], notepad_path: Option<&str>) -> String {
    if stats.is_empty() {
        return "[FILE CHANGES SUMMARY]\nNo file changes detected.\n".to_string();
    }
    let mut lines = vec!["[FILE CHANGES SUMMARY]".to_string()];
    let sections: [(GitFileStatus, &str); 3] = [
        (GitFileStatus::Modified, "Modified files:"),
        (GitFileStatus::Added, "Created files:"),
        (GitFileStatus::Deleted, "Deleted files:"),
    ];
    for (status, heading) in sections {
        let matching: Vec<&GitFileStat> =
            stats.iter().filter(|stat| stat.status == status).collect();
        if matching.is_empty() {
            continue;
        }
        lines.push(heading.to_string());
        for stat in matching {
            let detail = match status {
                GitFileStatus::Modified => format!("(+{}, -{})", stat.added, stat.removed),
                GitFileStatus::Added => format!("(+{})", stat.added),
                GitFileStatus::Deleted => format!("(-{})", stat.removed),
            };
            lines.push(format!("  {}  {detail}", escape_display_path(&stat.path)));
        }
        lines.push(String::new());
    }
    if let Some(notepad) = notepad_path.filter(|path| !path.is_empty()) {
        let normalized = notepad.replace('\\', "/");
        if let Some(stat) = stats
            .iter()
            .find(|stat| stat.path.replace('\\', "/") == normalized)
        {
            lines.push("[NOTEPAD UPDATED]".to_string());
            lines.push(format!(
                "  {}  (+{})",
                escape_display_path(&stat.path),
                stat.added
            ));
            lines.push(String::new());
        }
    }
    lines.join("\n")
}

/// `git ... -z` never quotes paths, so a name holding a newline or other control character would
/// otherwise print as extra lines inside a summary that is injected into a prompt. Mirrors
/// `JSON.stringify` for the quotes and short escapes, then forces every remaining control
/// character (and the two Unicode line separators) into a `\uXXXX` escape.
fn is_unsafe_display_char(character: char) -> bool {
    character.is_control() || character == '\u{2028}' || character == '\u{2029}'
}

fn escape_display_path(path: &str) -> String {
    if !path.chars().any(is_unsafe_display_char) {
        return path.to_string();
    }
    let mut quoted = String::with_capacity(path.len() + 2);
    quoted.push('"');
    for character in path.chars() {
        match character {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            '\u{8}' => quoted.push_str("\\b"),
            '\u{c}' => quoted.push_str("\\f"),
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            '\t' => quoted.push_str("\\t"),
            unsafe_character if is_unsafe_display_char(unsafe_character) => {
                quoted.push_str(&format!("\\u{:04x}", unsafe_character as u32));
            }
            printable => quoted.push(printable),
        }
    }
    quoted.push('"');
    quoted
}
