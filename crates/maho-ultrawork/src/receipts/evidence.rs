//! Checks and edits seen in the session branch before an answer.

use maho_ext_api::SessionEntry;
use regex::Regex;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::LazyLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckKind {
    Test,
    Typecheck,
    Lint,
    Build,
    Run,
    Lsp,
    Lookup,
}

impl CheckKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Test => "test",
            Self::Typecheck => "typecheck",
            Self::Lint => "lint",
            Self::Build => "build",
            Self::Run => "run",
            Self::Lsp => "lsp",
            Self::Lookup => "lookup",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Passed,
    Failed,
    Unknown,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    pub at: usize,
    pub entry_id: String,
    pub kind: CheckKind,
    pub outcome: Outcome,
    pub command: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edit {
    pub at: usize,
    pub entry_id: String,
    pub paths: Vec<String>,
    pub relevant: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Timeline {
    pub checks: Vec<Check>,
    pub edits: Vec<Edit>,
}

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|error| panic!("evidence pattern {pattern}: {error}"))
}

const SHELL_TOOLS: [&str; 3] = ["bash", "interactive_bash", "git_bash"];
const EVAL_TOOLS: [&str; 1] = ["eval"];
const LSP_DIAGNOSTIC_TOOLS: [&str; 2] = ["lsp_diagnostics", "diagnostics"];
const LOOKUP_TOOLS: [&str; 8] = [
    "read",
    "grep",
    "glob",
    "find",
    "ls",
    "lsp_goto_definition",
    "lsp_find_references",
    "lsp_symbols",
];
const EDIT_TOOLS: [&str; 3] = ["edit", "write", "apply_patch"];
const NOTIFICATION_TYPES: [&str; 2] =
    ["senpi-terminal:notification", "senpi-codemode:notification"];

static HEREDOC: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r#"(?s)<<-?\s*['"]?([A-Za-z_][A-Za-z0-9_]*)['"]?[^\n]*\n.*?\n\s*([A-Za-z_][A-Za-z0-9_]*)\s*(?:\n|$)"#,
    )
});
static SEGMENT_SPLIT: LazyLock<Regex> = LazyLock::new(|| re(r"&&|\|\||[;|\n]"));
static EVAL_COMMAND: LazyLock<Regex> =
    LazyLock::new(|| re(r#"command\s*:\s*(?:"((?:[^"\\]|\\.)*)"|'((?:[^'\\]|\\.)*)'|`([^`]*)`)"#));
static EXIT_TEXT: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)(?:exited with code|exit code|exit status)[:\s]+(-?\d+)"));
static FAIL_SIGNATURE: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?m)\b([1-9]\d*)\s+failed\b|\bFAIL(?:ED)?\b|\berror TS\d{4}\b|\bAssertionError\b|\bassertion failed\b|^error(?:\[[A-Z0-9]+\])?:|\bFound ([1-9]\d*) errors?\b",
    )
});
static PASS_SIGNATURE: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)\b0\s+failed\b|\b\d+\s+passed\b|\bFound 0 errors?\b|\bNo diagnostics found\b|\btest result: ok\b",
    )
});

fn wrapper_skip(words: &[&str]) -> usize {
    let mut index = 0;
    while index < words.len() {
        let word = words[index];
        if word.contains('=') && !word.starts_with('-') && index == 0 {
            index += 1;
            continue;
        }
        match word {
            "env" | "time" | "nohup" | "command" | "sudo" | "exec" => {
                index += 1;
                while index < words.len()
                    && (words[index].starts_with('-') || words[index].contains('='))
                {
                    index += 1;
                }
            }
            _ => break,
        }
    }
    index
}

fn strip_quotes(text: &str) -> &str {
    text.trim()
        .trim_matches(|character| character == '"' || character == '\'')
}

fn classify_script(name: &str) -> CheckKind {
    let name = name.to_ascii_lowercase();
    if name.contains("test") || name.contains("spec") {
        CheckKind::Test
    } else if name.contains("typecheck") || name.contains("type-check") || name == "tsc" {
        CheckKind::Typecheck
    } else if name.contains("lint") || name.contains("clippy") {
        CheckKind::Lint
    } else if name.contains("build") || name.contains("compile") {
        CheckKind::Build
    } else {
        CheckKind::Run
    }
}

fn classify_words(words: &[&str], depth: usize) -> Option<CheckKind> {
    let words = &words[wrapper_skip(words)..];
    let (&program, rest) = words.split_first()?;
    let program = program.rsplit('/').next().unwrap_or(program);
    let first = rest.first().copied().unwrap_or("");
    if depth < 3 {
        match program {
            "bash" | "sh" | "zsh" => {
                if let Some(position) = rest.iter().position(|word| *word == "-c" || *word == "-lc")
                {
                    let script = rest[position + 1..].join(" ");
                    return classify_command_depth(strip_quotes(&script), depth + 1);
                }
            }
            "ssh" => {
                let remote: Vec<&str> = rest
                    .iter()
                    .skip_while(|word| word.starts_with('-'))
                    .skip(1)
                    .copied()
                    .collect();
                if !remote.is_empty() {
                    return classify_command_depth(strip_quotes(&remote.join(" ")), depth + 1);
                }
            }
            "uv" | "poetry" | "pdm" | "hatch" | "rye" if first == "run" => {
                return classify_words(&rest[1..], depth + 1);
            }
            "pipx" if first == "run" => return classify_words(&rest[1..], depth + 1),
            "npx" | "bunx" | "pnpx" => return classify_words(rest, depth + 1),
            _ => {}
        }
    }
    let kind = match (program, first) {
        ("cargo", "test" | "nextest") => CheckKind::Test,
        ("cargo", "check") => CheckKind::Typecheck,
        ("cargo", "clippy") => CheckKind::Lint,
        ("cargo", "build") => CheckKind::Build,
        ("cargo", "fmt") => CheckKind::Lint,
        ("cargo", _) => CheckKind::Run,
        ("go", "test") => CheckKind::Test,
        ("go", "vet") => CheckKind::Lint,
        ("go", "build") => CheckKind::Build,
        ("bun", "test") => CheckKind::Test,
        ("deno", "test") => CheckKind::Test,
        ("deno", "check") => CheckKind::Typecheck,
        ("deno", "lint") => CheckKind::Lint,
        ("npm" | "pnpm" | "yarn" | "bun", "run") => {
            classify_script(rest.get(1).copied().unwrap_or(""))
        }
        ("npm" | "pnpm" | "yarn", "test" | "t") => CheckKind::Test,
        ("npm" | "pnpm" | "yarn", script) if !script.is_empty() && !script.starts_with('-') => {
            classify_script(script)
        }
        ("make" | "just" | "task", target) => {
            if target.is_empty() {
                CheckKind::Build
            } else {
                classify_script(target)
            }
        }
        ("pytest" | "jest" | "vitest" | "mocha" | "rspec" | "phpunit" | "ctest", _) => {
            CheckKind::Test
        }
        ("python" | "python3", "-m") if rest.get(1).is_some_and(|m| *m == "pytest") => {
            CheckKind::Test
        }
        ("tsc" | "mypy" | "pyright" | "vue-tsc", _) => CheckKind::Typecheck,
        ("eslint" | "ruff" | "clippy" | "biome" | "golangci-lint" | "shellcheck", _) => {
            CheckKind::Lint
        }
        ("rustc" | "gcc" | "clang" | "javac" | "cmake" | "ninja" | "webpack" | "vite", _) => {
            CheckKind::Build
        }
        _ => CheckKind::Run,
    };
    Some(kind)
}

fn classify_command_depth(command: &str, depth: usize) -> Option<CheckKind> {
    let without_heredocs = HEREDOC.replace_all(command, "\n");
    let mut strongest: Option<CheckKind> = None;
    for segment in SEGMENT_SPLIT.split(&without_heredocs) {
        let segment = segment.split('#').next().unwrap_or("").trim();
        if segment.is_empty() {
            continue;
        }
        let words: Vec<&str> = segment.split_whitespace().collect();
        let Some(kind) = classify_words(&words, depth) else {
            continue;
        };
        strongest = match (strongest, kind) {
            (None, kind) => Some(kind),
            (Some(CheckKind::Run), kind) => Some(kind),
            (current, _) => current,
        };
    }
    strongest
}

/// The check kind a shell command line performs; `None` for an empty command.
pub fn classify_command(command: &str) -> Option<CheckKind> {
    classify_command_depth(command, 0)
}

/// Outcome from an exit status (when known) and the output text; failure signatures win.
pub fn classify_outcome(exit_code: Option<i64>, output: &str) -> Outcome {
    if exit_code.is_some_and(|code| code != 0) || FAIL_SIGNATURE.is_match(output) {
        return Outcome::Failed;
    }
    if exit_code == Some(0) || PASS_SIGNATURE.is_match(output) {
        return Outcome::Passed;
    }
    Outcome::Unknown
}

/// True when an edited path is code (not docs, markdown, plans or `.omo/` state).
pub fn is_relevant_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/");
    let lower = normalized.to_ascii_lowercase();
    let file = lower.rsplit('/').next().unwrap_or(&lower);
    let doc_extension = [".md", ".mdx", ".txt", ".rst", ".adoc"]
        .iter()
        .any(|extension| file.ends_with(extension));
    let doc_dir = lower.starts_with(".omo/")
        || lower.contains("/.omo/")
        || lower.starts_with("docs/")
        || lower.contains("/docs/")
        || lower.contains("/plans/");
    !(doc_extension || doc_dir)
}

fn content_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn exit_code_of(details: Option<&Value>, text: &str) -> Option<i64> {
    let structured = details.and_then(|details| {
        ["exitCode", "exit_code", "code"]
            .iter()
            .find_map(|key| details.get(key).and_then(Value::as_i64))
    });
    structured.or_else(|| {
        EXIT_TEXT
            .captures(text)
            .and_then(|caps| caps.get(1))
            .and_then(|code| code.as_str().parse().ok())
    })
}

fn edit_paths(arguments: &Value) -> Vec<String> {
    let mut paths: Vec<String> = ["path", "file_path", "filePath", "file"]
        .iter()
        .filter_map(|key| arguments.get(key).and_then(Value::as_str))
        .map(str::to_owned)
        .collect();
    for key in ["input", "patch"] {
        if let Some(patch) = arguments.get(key).and_then(Value::as_str) {
            for line in patch.lines() {
                for marker in [
                    "*** Update File: ",
                    "*** Add File: ",
                    "*** Delete File: ",
                    "+++ b/",
                ] {
                    if let Some(path) = line.strip_prefix(marker) {
                        paths.push(path.trim().to_owned());
                    }
                }
            }
        }
    }
    paths.sort();
    paths.dedup();
    paths
}

fn message_of(entry: &SessionEntry) -> Option<&Value> {
    if entry.kind != "message" {
        return None;
    }
    entry.data.get("message")
}

/// The checks and edits of `entries` (a session branch, oldest first) up to `before` (exclusive).
pub fn build_timeline(entries: &[SessionEntry], before: usize) -> Timeline {
    let mut timeline = Timeline::default();
    let mut calls: HashMap<String, (String, Value)> = HashMap::new();
    for (at, entry) in entries.iter().enumerate().take(before) {
        if entry.kind == "custom_message" {
            let custom_type = entry
                .data
                .get("customType")
                .and_then(Value::as_str)
                .unwrap_or("");
            if NOTIFICATION_TYPES.contains(&custom_type) {
                let details = entry.data.get("details");
                let text = content_text(entry.data.get("content").unwrap_or(&Value::Null));
                let command = details
                    .and_then(|details| details.get("command"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let exit = exit_code_of(details, &text);
                if let Some(command) = command
                    && exit.is_some()
                    && let Some(kind) = classify_command(&command)
                {
                    timeline.checks.push(Check {
                        at,
                        entry_id: entry.id.clone(),
                        kind,
                        outcome: classify_outcome(exit, &text),
                        command: Some(command),
                    });
                }
            }
            continue;
        }
        let Some(message) = message_of(entry) else {
            continue;
        };
        match message.get("role").and_then(Value::as_str) {
            Some("assistant") => {
                for block in message
                    .get("content")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    if block.get("type").and_then(Value::as_str) == Some("toolCall")
                        && let (Some(id), Some(name)) = (
                            block.get("id").and_then(Value::as_str),
                            block.get("name").and_then(Value::as_str),
                        )
                    {
                        let arguments = block.get("arguments").cloned().unwrap_or(Value::Null);
                        calls.insert(id.to_owned(), (name.to_owned(), arguments));
                    }
                }
            }
            Some("toolResult") => {
                let tool_name = message
                    .get("toolName")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let arguments = message
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .and_then(|id| calls.get(id))
                    .map(|(_, arguments)| arguments.clone())
                    .unwrap_or(Value::Null);
                let is_error = message
                    .get("isError")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let text = content_text(message.get("content").unwrap_or(&Value::Null));
                let details = message.get("details");
                record_result(
                    &mut timeline,
                    at,
                    &entry.id,
                    &tool_name,
                    &arguments,
                    is_error,
                    &text,
                    details,
                );
            }
            _ => {}
        }
    }
    timeline
}

#[allow(clippy::too_many_arguments)]
fn record_result(
    timeline: &mut Timeline,
    at: usize,
    entry_id: &str,
    tool_name: &str,
    arguments: &Value,
    is_error: bool,
    text: &str,
    details: Option<&Value>,
) {
    let background = arguments
        .get("run_in_background")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if SHELL_TOOLS.contains(&tool_name) {
        if background {
            return;
        }
        let Some(command) = arguments.get("command").and_then(Value::as_str) else {
            return;
        };
        let Some(kind) = classify_command(command) else {
            return;
        };
        let exit = Some(exit_code_of(details, text).unwrap_or(i64::from(is_error)));
        timeline.checks.push(Check {
            at,
            entry_id: entry_id.to_owned(),
            kind,
            outcome: classify_outcome(exit, text),
            command: Some(command.to_owned()),
        });
    } else if EVAL_TOOLS.contains(&tool_name) {
        let code = arguments.get("code").and_then(Value::as_str).unwrap_or("");
        for caps in EVAL_COMMAND.captures_iter(code) {
            let Some(command) = caps.get(1).or(caps.get(2)).or(caps.get(3)) else {
                continue;
            };
            let Some(kind) = classify_command(command.as_str()) else {
                continue;
            };
            let exit = exit_code_of(details, text).or(is_error.then_some(1));
            timeline.checks.push(Check {
                at,
                entry_id: entry_id.to_owned(),
                kind,
                outcome: classify_outcome(exit, text),
                command: Some(command.as_str().to_owned()),
            });
        }
    } else if LSP_DIAGNOSTIC_TOOLS.contains(&tool_name) {
        timeline.checks.push(Check {
            at,
            entry_id: entry_id.to_owned(),
            kind: CheckKind::Lsp,
            outcome: if is_error {
                Outcome::Unknown
            } else {
                classify_outcome(None, text)
            },
            command: None,
        });
    } else if LOOKUP_TOOLS.contains(&tool_name) || tool_name.starts_with("ast_grep") {
        timeline.checks.push(Check {
            at,
            entry_id: entry_id.to_owned(),
            kind: CheckKind::Lookup,
            outcome: if is_error {
                Outcome::Failed
            } else {
                Outcome::Passed
            },
            command: None,
        });
    } else if EDIT_TOOLS.contains(&tool_name) && !is_error {
        let paths = edit_paths(arguments);
        let relevant = paths.iter().any(|path| is_relevant_path(path));
        timeline.edits.push(Edit {
            at,
            entry_id: entry_id.to_owned(),
            paths,
            relevant,
        });
    }
}
