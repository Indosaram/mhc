//! Session scope: every subcommand except `help` works on exactly one
//! `.omo/ulw-loop/<session-id>/` directory, chosen by flag or env, never implicitly.

use crate::args::Args;
use crate::error::{UlwError, UlwResult};
use serde_json::json;
use std::path::Path;

/// Env names consulted in order when `--session-id` is absent (interface fact).
pub const SESSION_ENV_NAMES: [&str; 4] = [
    "OMO_ULW_LOOP_SESSION_ID",
    "CODEX_SESSION_ID",
    "CODEX_THREAD_ID",
    "PI_SESSION_ID",
];

/// Turns a raw session id into a safe single directory name; `None` when nothing usable remains.
pub fn normalize_session_id(raw: &str) -> Option<String> {
    let joined = raw
        .split(['/', '\\'])
        .filter(|segment| !segment.is_empty() && *segment != "." && *segment != "..")
        .collect::<Vec<_>>()
        .join("-");
    let mut mapped = String::with_capacity(joined.len());
    for ch in joined.chars() {
        let ch = if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            ch
        } else {
            '-'
        };
        if ch == '-' && mapped.ends_with('-') {
            continue;
        }
        mapped.push(ch);
    }
    let trimmed = mapped
        .trim_start_matches('.')
        .trim_matches(|c| c == '.' || c == '-');
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Sorted names of the session directories under `.omo/ulw-loop/`.
pub fn existing_session_ids(repo_root: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(repo_root.join(".omo").join("ulw-loop")) else {
        return Vec::new();
    };
    let mut ids: Vec<String> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name != "revisions" && name != "tmp" && !name.starts_with('.'))
        .collect();
    ids.sort();
    ids
}

/// Resolves the session directory name from `--session-id` or the env names.
pub fn resolve_session_id(
    args: &Args,
    env: &dyn Fn(&str) -> Option<String>,
    repo_root: &Path,
) -> UlwResult<String> {
    if args.has_flag_form("session-id") {
        return args
            .value("session-id")
            .and_then(|value| normalize_session_id(&value))
            .ok_or_else(|| {
                UlwError::new(
                    "ULW_LOOP_SESSION_ID_REQUIRED",
                    "--session-id needs a non-empty value. Subprocess, eval and hook contexts do not \
                     inherit the session env, so pass the id explicitly, for example: \
                     mhc ulw-loop status --session-id my-session --json",
                )
            });
    }
    for name in SESSION_ENV_NAMES {
        if let Some(id) = env(name).as_deref().and_then(normalize_session_id) {
            return Ok(id);
        }
    }
    let existing = existing_session_ids(repo_root);
    let mut message = format!(
        "no ulw-loop session scope: the shared .omo/ulw-loop root is never used implicitly. \
         Pass --session-id <id> or set one of {}.",
        SESSION_ENV_NAMES.join(", ")
    );
    if !existing.is_empty() {
        message.push_str(&format!(" Existing sessions: {}.", existing.join(", ")));
    }
    let mut error = UlwError::new("ULW_LOOP_SESSION_SCOPE_REQUIRED", message);
    if !existing.is_empty() {
        error = error.with_details(json!({ "existingSessionIds": existing }));
    }
    Err(error)
}
