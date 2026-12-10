//! The memory-repository mirror (`/memory-repository`, `docs/cleanroom/specs/memory-surface.md`
//! §3.6): a push-only copy of the store's `main`, separate from `memory.sync.remote`.
//!
//! The URL lives in the repo-local git config key [`URL_KEY`] and every attempt is appended to
//! [`LOG_FILE`] in the git dir; both names are what existing stores already carry.
use std::io::Write;
use std::path::PathBuf;

use crate::engine::{MemoryStore, PUSH_TIMEOUT, run_git};

/// The repo-local git config key holding the mirror URL.
pub const URL_KEY: &str = "omo.memoryRepository.url";
/// The push log in the repository's git dir.
pub const LOG_FILE: &str = "memory-repository-push.log";

const SEPARATOR: &str = "---";

/// The configured mirror URL.
pub fn url(store: &MemoryStore) -> Option<String> {
    store
        .git(&["config", "--local", "--get", URL_KEY])
        .ok()
        .filter(|output| output.success)
        .map(|output| output.text().trim().to_owned())
        .filter(|url| !url.is_empty())
}

pub fn set_url(store: &MemoryStore, url: &str) -> Result<(), String> {
    store
        .git_ok(&store.paths.repo, &["config", "--local", URL_KEY, url])
        .map(drop)
}

/// Remove the key; `false` when it was not set.
pub fn unset_url(store: &MemoryStore) -> Result<bool, String> {
    if url(store).is_none() {
        return Ok(false);
    }
    store
        .git_ok(
            &store.paths.repo,
            &["config", "--local", "--unset-all", URL_KEY],
        )
        .map(|_| true)
}

/// `url` with any `user[:password]@` part replaced by `***@`.
pub fn redact(url: &str) -> String {
    let (scheme, rest) = match url.find("://") {
        Some(index) => url.split_at(index + 3),
        None => ("", url),
    };
    let authority_end = if scheme.is_empty() {
        rest.find(':').unwrap_or(rest.len())
    } else {
        rest.find('/').unwrap_or(rest.len())
    };
    match rest[..authority_end].rfind('@') {
        Some(at) => format!("{scheme}***{}", &rest[at..]),
        None => url.to_owned(),
    }
}

pub fn log_path(store: &MemoryStore) -> PathBuf {
    store.paths.repo.join(".git").join(LOG_FILE)
}

fn state_path(store: &MemoryStore) -> PathBuf {
    store.paths.push_queue.join("mirror-state.json")
}

/// The last mirror push failure, until a later mirror push succeeds.
pub fn failure(store: &MemoryStore) -> Option<String> {
    let text = std::fs::read_to_string(state_path(store)).ok()?;
    serde_json::from_str::<serde_json::Value>(&text)
        .ok()?
        .get("reason")?
        .as_str()
        .map(str::to_owned)
}

/// How one push attempt ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushOutcome {
    pub ok: bool,
    /// git's output, or why git could not run.
    pub detail: String,
}

/// Push `HEAD` to the mirror's `main` now and log the attempt.
pub fn push(store: &MemoryStore) -> Result<PushOutcome, String> {
    let url = url(store).ok_or_else(|| "no memory repository is configured".to_owned())?;
    let head = store
        .head()
        .map_or_else(|| "none".to_owned(), |sha| crate::commands::short_sha(&sha));
    let branch = store
        .git(&["rev-parse", "--abbrev-ref", "HEAD"])
        .ok()
        .filter(|output| output.success)
        .map_or_else(
            || "unknown".to_owned(),
            |output| output.text().trim().to_owned(),
        );
    let attempt = run_git(
        &store.paths.repo,
        &store.hooks_dir(),
        &["push", "--porcelain", &url, "HEAD:refs/heads/main"],
        None,
        PUSH_TIMEOUT,
    );
    let (ok, detail, code) = match attempt {
        Ok(output) => (
            output.success,
            format!("{}{}", output.text(), output.stderr)
                .trim()
                .to_owned(),
            output
                .code
                .map_or_else(|| "signal".to_owned(), |code| code.to_string()),
        ),
        Err(error) => (false, error, "none".to_owned()),
    };
    let block = format!(
        "{SEPARATOR} {} {head} {branch}\n{}\nexit={code}\n",
        crate::engine::now_iso(),
        crate::redact::redact_secret_like_material(&detail.replace(&url, &redact(&url)))
    );
    let logged = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path(store))
        .and_then(|mut file| file.write_all(block.as_bytes()));
    if let Err(error) = logged {
        crate::engine::warn(&format!("memory repository log: {error}"));
    }
    let state = state_path(store);
    if ok {
        let _ignored = std::fs::remove_file(state);
    } else {
        let reason = detail
            .lines()
            .map(str::trim)
            .rfind(|line| !line.is_empty())
            .unwrap_or("push failed")
            .to_owned();
        let _ignored = crate::engine::write_atomic(
            &state,
            serde_json::json!({ "reason": reason })
                .to_string()
                .as_bytes(),
        );
    }
    Ok(PushOutcome { ok, detail })
}

/// The log's lines, oldest first.
pub fn log_lines(store: &MemoryStore) -> Vec<String> {
    std::fs::read_to_string(log_path(store))
        .map(|text| text.lines().map(str::to_owned).collect())
        .unwrap_or_default()
}

/// The commit of the newest attempt that exited 0.
fn last_pushed(lines: &[String]) -> Option<String> {
    let mut current: Option<String> = None;
    let mut pushed = None;
    for line in lines {
        if let Some(rest) = line.strip_prefix(&format!("{SEPARATOR} ")) {
            current = rest.split_whitespace().nth(1).map(str::to_owned);
        } else if line == "exit=0" {
            pushed.clone_from(&current);
        }
    }
    pushed.filter(|sha| sha != "none")
}

/// Commits since the last successful push; 0 when unknown.
pub fn ahead(store: &MemoryStore) -> usize {
    let Some(sha) = last_pushed(&log_lines(store)) else {
        return 0;
    };
    store
        .git(&["rev-list", "--count", &format!("{sha}..HEAD")])
        .ok()
        .filter(|output| output.success)
        .and_then(|output| output.text().trim().parse().ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_are_redacted() {
        assert_eq!(redact("https://u:p@host/x.git"), "https://***@host/x.git");
        assert_eq!(redact("https://host/x.git"), "https://host/x.git");
        assert_eq!(redact("git@host:me/x.git"), "***@host:me/x.git");
        assert_eq!(redact("file:///tmp/a@b/x.git"), "file:///tmp/a@b/x.git");
    }

    #[test]
    fn the_newest_successful_attempt_is_the_pushed_commit() {
        let lines: Vec<String> = [
            "--- 2026-12-10T00:00:00.000Z 1111111 main",
            "ok",
            "exit=0",
            "--- 2026-12-10T00:01:00.000Z 2222222 main",
            "rejected",
            "exit=1",
        ]
        .iter()
        .map(|line| (*line).to_owned())
        .collect();
        assert_eq!(last_pushed(&lines).as_deref(), Some("1111111"));
        assert_eq!(last_pushed(&[]), None);
    }
}
