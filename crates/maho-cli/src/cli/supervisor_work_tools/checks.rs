//! Typed done checks of a `supervisor_submit_work` call, mirrored from the Ferryx hub's check
//! model (`lanes/checks.rs` `admit_check` and `lanes/signals.rs` `DoneSignal`).
//!
//! Each check is one closed object with a `kind` and only that kind's fields, sent to the hub in
//! the model-facing names it parses (`pr_merged`, `file_hash`, `http`, `stdout_pattern`,
//! `timeout`, `body_pattern`) with an optional 1-based `requirement`. The engine refuses what is
//! malformed or plainly unrunnable (a shell string, a path outside the worktree, an out-of-range
//! timeout); the hub's admission stays authoritative and runs every admitted check itself.
use std::path::{Component, Path};

use serde::Deserialize;
use serde_json::{Map, Value, json};

/// Longest a command check may run (the hub's `MAX_COMMAND_TIMEOUT_SECS`).
pub(super) const MAX_COMMAND_TIMEOUT_SECS: u64 = 120;
const MAX_ARGV: usize = 32;
const MAX_ARG_CHARS: usize = 1_024;
const MAX_PATH_CHARS: usize = 1_024;
const MAX_PATTERN_CHARS: usize = 500;
const MAX_QUESTION_CHARS: usize = 500;
const MAX_URL_CHARS: usize = 2_048;
const MAX_EQUALS_CHARS: usize = 1_000;
/// Programs that are shells: their `-c` string is a script nobody admitted.
const SHELLS: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "dash",
    "fish",
    "ksh",
    "cmd",
    "cmd.exe",
    "powershell",
    "pwsh",
];
const SHELL_SCRIPT_FLAGS: &[&str] = &["-c", "/c", "/C", "-Command", "-command"];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CommandCheck {
    argv: Vec<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    timeout: Option<u64>,
    #[serde(default)]
    stdout_pattern: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PrMergedCheck {
    repo: String,
    #[serde(default)]
    number: Option<u64>,
    #[serde(default)]
    branch: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileHashCheck {
    path: String,
    sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JsonFieldCheck {
    path: String,
    pointer: String,
    equals: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HttpCheck {
    url: String,
    #[serde(default)]
    status: Option<u16>,
    #[serde(default)]
    body_pattern: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnerConfirmsCheck {
    question: String,
}

/// The JSON schema of one `checks` entry, as the model reads it.
pub(super) fn check_schema() -> Value {
    json!({"type":"object","required":["kind"],"properties":{
        "kind":{"type":"string","enum":["command","pr_merged","file_hash","json_field","http","owner_confirms"],"description":"command: run argv without a shell. pr_merged: a GitHub pull request is merged. file_hash: a worktree file has this sha256. json_field: a worktree JSON file's field equals a value. http: a URL answers a status/body. owner_confirms: last resort when nothing can run; the owner answers the question."},
        "requirement":{"type":"integer","minimum":1,"description":"1-based requirement this check verifies. Give it on every check or on none; without it checks pair with requirements in order."},
        "argv":{"type":"array","minItems":1,"maxItems":MAX_ARGV,"items":{"type":"string","maxLength":MAX_ARG_CHARS},"description":"command: program and arguments, e.g. [\"cargo\",\"test\"]. No shell, no `sh -c`."},
        "cwd":{"type":"string","maxLength":MAX_PATH_CHARS,"description":"command: directory relative to the worktree."},
        "timeout":{"type":"integer","minimum":1,"maximum":MAX_COMMAND_TIMEOUT_SECS,"description":"command: seconds the program may run."},
        "stdout_pattern":{"type":"string","maxLength":MAX_PATTERN_CHARS,"description":"command: regex its stdout must match."},
        "repo":{"type":"string","description":"pr_merged: owner/repo."},
        "number":{"type":"integer","minimum":1,"description":"pr_merged: pull request number (or give branch)."},
        "branch":{"type":"string","description":"pr_merged: head branch of the pull request (or give number)."},
        "path":{"type":"string","maxLength":MAX_PATH_CHARS,"description":"file_hash/json_field: file path relative to the worktree."},
        "sha256":{"type":"string","minLength":64,"maxLength":64,"description":"file_hash: expected lowercase hex sha256."},
        "pointer":{"type":"string","description":"json_field: RFC 6901 pointer such as /version."},
        "equals":{"type":"string","maxLength":MAX_EQUALS_CHARS,"description":"json_field: expected value (text of a string field, JSON rendering otherwise)."},
        "url":{"type":"string","maxLength":MAX_URL_CHARS,"description":"http: http(s) URL."},
        "status":{"type":"integer","minimum":100,"maximum":599,"description":"http: expected status (default 200)."},
        "body_pattern":{"type":"string","maxLength":MAX_PATTERN_CHARS,"description":"http: regex the body must match."},
        "question":{"type":"string","maxLength":MAX_QUESTION_CHARS,"description":"owner_confirms: the yes/no question the owner answers."}}})
}

fn text(field: &str, value: &str, max: usize) -> Result<String, String> {
    super::bounded(field, value, max)
}

/// A path the check reads must stay inside the worktree: relative, no `..`, no home or variable.
fn worktree_path(field: &str, value: &str) -> Result<String, String> {
    let value = text(field, value, MAX_PATH_CHARS)?;
    let path = Path::new(&value);
    if path.is_absolute()
        || value.starts_with(['~', '$', '/', '\\'])
        || value.contains(':')
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(format!(
            "{field} {value} must be a path relative to the worktree, without `..`"
        ));
    }
    Ok(value)
}

fn pattern(field: &str, value: Option<String>) -> Result<Option<String>, String> {
    value
        .map(|value| text(field, &value, MAX_PATTERN_CHARS))
        .transpose()
}

fn command(check: CommandCheck) -> Result<Map<String, Value>, String> {
    if check.argv.is_empty() || check.argv.len() > MAX_ARGV {
        return Err(format!("command argv needs 1 to {MAX_ARGV} words"));
    }
    if check.argv[0].trim().is_empty() {
        return Err("command argv[0] must name a program".into());
    }
    if check
        .argv
        .iter()
        .any(|arg| arg.chars().count() > MAX_ARG_CHARS || arg.contains('\0'))
    {
        return Err(format!(
            "every command argv word must be at most {MAX_ARG_CHARS} characters"
        ));
    }
    let program = check.argv[0]
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if SHELLS.contains(&program.as_str())
        && check
            .argv
            .iter()
            .skip(1)
            .any(|arg| SHELL_SCRIPT_FLAGS.contains(&arg.as_str()))
    {
        return Err(
            "command runs a shell string; give the program and its arguments as argv".into(),
        );
    }
    if let Some(timeout) = check.timeout
        && !(1..=MAX_COMMAND_TIMEOUT_SECS).contains(&timeout)
    {
        return Err(format!(
            "command timeout must be 1 to {MAX_COMMAND_TIMEOUT_SECS} seconds"
        ));
    }
    let mut fields = Map::new();
    fields.insert("argv".into(), json!(check.argv));
    if let Some(cwd) = check.cwd {
        fields.insert("cwd".into(), json!(worktree_path("command cwd", &cwd)?));
    }
    if let Some(timeout) = check.timeout {
        fields.insert("timeout".into(), json!(timeout));
    }
    if let Some(stdout) = pattern("stdout_pattern", check.stdout_pattern)? {
        fields.insert("stdout_pattern".into(), json!(stdout));
    }
    Ok(fields)
}

fn pr_merged(check: PrMergedCheck) -> Result<Map<String, Value>, String> {
    let repo = check.repo.trim();
    let valid_repo = repo.split('/').count() == 2
        && repo.split('/').all(|part| {
            !part.is_empty()
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        });
    if !valid_repo {
        return Err(format!("pr_merged repo {repo} is not owner/repo"));
    }
    let mut fields = Map::new();
    fields.insert("repo".into(), json!(repo));
    match (check.number, check.branch.as_deref().map(str::trim)) {
        (Some(number), None) if number > 0 => {
            fields.insert("number".into(), json!(number));
        }
        (None, Some(branch))
            if !branch.is_empty()
                && branch.chars().count() <= 255
                && !branch.contains(char::is_whitespace) =>
        {
            fields.insert("branch".into(), json!(branch));
        }
        _ => {
            return Err(
                "pr_merged needs either a pull request number or a branch without spaces".into(),
            );
        }
    }
    Ok(fields)
}

fn file_hash(check: FileHashCheck) -> Result<Map<String, Value>, String> {
    let sha256 = check.sha256.trim().to_ascii_lowercase();
    if sha256.len() != 64 || !sha256.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("file_hash sha256 must be 64 hex characters".into());
    }
    let mut fields = Map::new();
    fields.insert(
        "path".into(),
        json!(worktree_path("file_hash path", &check.path)?),
    );
    fields.insert("sha256".into(), json!(sha256));
    Ok(fields)
}

fn json_field(check: JsonFieldCheck) -> Result<Map<String, Value>, String> {
    if !check.pointer.is_empty() && !check.pointer.starts_with('/') {
        return Err(format!(
            "json_field pointer {} must start with `/`",
            check.pointer
        ));
    }
    if check.pointer.chars().count() > MAX_PATH_CHARS {
        return Err(format!(
            "json_field pointer exceeds {MAX_PATH_CHARS} characters"
        ));
    }
    if check.equals.chars().count() > MAX_EQUALS_CHARS {
        return Err(format!(
            "json_field equals exceeds {MAX_EQUALS_CHARS} characters"
        ));
    }
    let mut fields = Map::new();
    fields.insert(
        "path".into(),
        json!(worktree_path("json_field path", &check.path)?),
    );
    fields.insert("pointer".into(), json!(check.pointer));
    fields.insert("equals".into(), json!(check.equals));
    Ok(fields)
}

/// An http(s) URL with a host; the scheme decides, nothing is fetched here.
pub(super) fn http_url(field: &str, value: &str) -> Result<String, String> {
    let url = text(field, value, MAX_URL_CHARS)?;
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .ok_or_else(|| format!("{field} must be an http or https URL"))?;
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if host.is_empty() || url.contains(char::is_whitespace) {
        return Err(format!("{field} must be an http or https URL with a host"));
    }
    Ok(url)
}

fn http(check: HttpCheck) -> Result<Map<String, Value>, String> {
    let mut fields = Map::new();
    fields.insert("url".into(), json!(http_url("http url", &check.url)?));
    if let Some(status) = check.status {
        if !(100..=599).contains(&status) {
            return Err(format!("http status {status} is not an HTTP status"));
        }
        fields.insert("status".into(), json!(status));
    }
    if let Some(body) = pattern("body_pattern", check.body_pattern)? {
        fields.insert("body_pattern".into(), json!(body));
    }
    Ok(fields)
}

fn owner_confirms(check: OwnerConfirmsCheck) -> Result<Map<String, Value>, String> {
    let mut fields = Map::new();
    fields.insert(
        "question".into(),
        json!(text(
            "owner_confirms question",
            &check.question,
            MAX_QUESTION_CHARS
        )?),
    );
    Ok(fields)
}

fn typed<T: for<'de> Deserialize<'de>>(kind: &str, rest: Map<String, Value>) -> Result<T, String> {
    serde_json::from_value(Value::Object(rest)).map_err(|error| format!("{kind} check: {error}"))
}

/// One `checks` entry, validated, in the hub's wire form; `requirement` is its 1-based target.
fn check(raw: Value, position: usize) -> Result<(Option<u64>, Value), String> {
    let Value::Object(mut rest) = raw else {
        return Err(format!("check {position} is not an object"));
    };
    let kind = match rest.remove("kind") {
        Some(Value::String(kind)) => kind,
        _ => return Err(format!("check {position} needs a string kind")),
    };
    let requirement = match rest.remove("requirement") {
        None => None,
        Some(number) => Some(
            number
                .as_u64()
                .filter(|number| *number >= 1)
                .ok_or_else(|| format!("check {position} requirement must be a 1-based number"))?,
        ),
    };
    let mut fields = match kind.as_str() {
        "command" => command(typed(&kind, rest)?),
        "pr_merged" => pr_merged(typed(&kind, rest)?),
        "file_hash" => file_hash(typed(&kind, rest)?),
        "json_field" => json_field(typed(&kind, rest)?),
        "http" => http(typed(&kind, rest)?),
        "owner_confirms" => owner_confirms(typed(&kind, rest)?),
        other => Err(format!(
            "unknown check kind {other:?}; use command, pr_merged, file_hash, json_field, http or owner_confirms"
        )),
    }
    .map_err(|error| format!("check {position}: {error}"))?;
    fields.insert("kind".into(), json!(kind));
    if let Some(requirement) = requirement {
        fields.insert("requirement".into(), json!(requirement));
    }
    Ok((requirement, Value::Object(fields)))
}

/// The validated `checks` of a submit with `requirements` requirements: every check names a
/// requirement or none does, each requirement has at most one, and every target exists.
pub(super) fn checks_payload(raw: Vec<Value>, requirements: usize) -> Result<Vec<Value>, String> {
    let mut targeted = vec![false; requirements];
    let mut checks = Vec::with_capacity(raw.len());
    let mut named = None;
    for (index, raw) in raw.into_iter().enumerate() {
        let position = index + 1;
        let (requirement, value) = check(raw, position)?;
        if *named.get_or_insert(requirement.is_some()) != requirement.is_some() {
            return Err(
                "give every check a requirement, or none (then checks pair with requirements in order)"
                    .into(),
            );
        }
        let target = requirement.map_or(index, |number| {
            usize::try_from(number - 1).unwrap_or(usize::MAX)
        });
        let slot = targeted.get_mut(target).ok_or_else(|| {
            format!(
                "check {position} is for requirement {}, but only {requirements} were given",
                target + 1
            )
        })?;
        if std::mem::replace(slot, true) {
            return Err(format!(
                "requirement {} has two checks; split it into two requirements",
                target + 1
            ));
        }
        checks.push(value);
    }
    Ok(checks)
}
