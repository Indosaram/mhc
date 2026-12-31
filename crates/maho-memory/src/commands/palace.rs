//! `/palace` (`docs/cleanroom/specs/memory-surface.md` §3.11): one self-contained HTML view of
//! the identity's committed memory, history, reflection outcomes and people links.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::{CommandScope, Reply};
use crate::engine::MemoryStore;
use crate::reflection::RunRecord;

const HISTORY: usize = 50;
const RUNS: usize = 20;
const REMOTE_ENV: [&str; 4] = ["TMUX", "SSH_CONNECTION", "SSH_TTY", "SSH_CLIENT"];

const STYLE: &str = "body{font:14px/1.5 system-ui,sans-serif;margin:2rem auto;max-width:960px;padding:0 1rem;color:#1d1d1f;background:#fbfbfd}\
h1{font-size:1.6rem}h2{border-bottom:1px solid #d2d2d7;padding-bottom:.25rem;margin-top:2rem}\
pre{white-space:pre-wrap;background:#f0f0f3;padding:.75rem;border-radius:6px}\
code{font:12px ui-monospace,monospace}table{border-collapse:collapse;width:100%}\
td,th{text-align:left;padding:.25rem .5rem;border-bottom:1px solid #e5e5ea;vertical-align:top}\
.muted{color:#6e6e73}\
@media (prefers-color-scheme:dark){body{background:#111;color:#eee}pre{background:#1c1c1e}td,th{border-color:#333}.muted{color:#999}}";

/// HTML-escape `text` after masking secret-like material.
fn clean(text: &str) -> String {
    crate::redact::redact_secret_like_material(text)
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn system_section(files: &[crate::engine::CommittedFile]) -> String {
    let mut out = String::from("<h2>System memory</h2>\n");
    for file in files.iter().filter(|file| file.path.starts_with("system/")) {
        let text = file.content.as_deref().unwrap_or("");
        let (description, body) = match crate::normalize::parse_memory_file(text) {
            Ok(parsed) => (parsed.frontmatter.description, parsed.body),
            Err(_) => ("(frontmatter invalid)".to_owned(), text.to_owned()),
        };
        out.push_str(&format!(
            "<h3><code>{}</code></h3>\n<p class=\"muted\">{}</p>\n<pre>{}</pre>\n",
            clean(&file.path),
            clean(&description),
            clean(body.trim())
        ));
    }
    out
}

fn index_section(files: &[crate::engine::CommittedFile]) -> String {
    let mut groups: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for file in files
        .iter()
        .filter(|file| !file.path.starts_with("system/"))
    {
        let top = file.path.split('/').next().unwrap_or("").to_owned();
        let description = file
            .content
            .as_deref()
            .and_then(|text| crate::normalize::parse_memory_file(text).ok())
            .map(|parsed| parsed.frontmatter.description)
            .unwrap_or_default();
        groups
            .entry(top)
            .or_default()
            .push((file.path.clone(), description));
    }
    let mut out = String::from("<h2>External memory</h2>\n");
    for (top, entries) in groups {
        out.push_str(&format!("<h3>{}/</h3>\n<table>\n", clean(&top)));
        for (path, description) in entries {
            out.push_str(&format!(
                "<tr><td><code>{}</code></td><td>{}</td></tr>\n",
                clean(&path),
                clean(&description)
            ));
        }
        out.push_str("</table>\n");
    }
    out
}

fn history_section(store: &MemoryStore) -> String {
    let limit = HISTORY.to_string();
    let output = store
        .git(&[
            "log",
            "-n",
            &limit,
            crate::git_log::LOG_FORMAT,
            "-z",
            "--name-only",
        ])
        .ok()
        .filter(|output| output.success)
        .map(|output| output.text())
        .unwrap_or_default();
    let mut out = String::from("<h2>Recent history</h2>\n<table>\n");
    for commit in crate::git_log::parse_log_with_paths(&output) {
        out.push_str(&format!(
            "<tr><td class=\"muted\">{}</td><td>{}<br><code>{}</code></td></tr>\n",
            clean(&commit.committed_at),
            clean(&commit.subject),
            clean(&commit.paths.unwrap_or_default().join(", "))
        ));
    }
    out.push_str("</table>\n");
    out
}

fn run_records(store: &MemoryStore) -> Vec<RunRecord> {
    let mut records: Vec<RunRecord> = std::fs::read_dir(store.paths.reflection.join("completions"))
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| {
                    RunRecord::parse(&std::fs::read_to_string(entry.path()).ok()?).ok()
                })
                .collect()
        })
        .unwrap_or_default();
    records.sort_by(|left, right| right.finished_at.cmp(&left.finished_at));
    records.truncate(RUNS);
    records
}

fn reflection_section(store: &MemoryStore) -> String {
    let mut out = String::from("<h2>Reflection outcomes</h2>\n<table>\n");
    for record in run_records(store) {
        out.push_str(&format!(
            "<tr><td class=\"muted\">{}</td><td>{}</td><td>{}</td><td>{} files</td></tr>\n",
            clean(&record.finished_at),
            clean(&record.run_id),
            clean(&record.outcome.to_string()),
            record.files_changed
        ));
    }
    out.push_str("</table>\n");
    out
}

fn people_section(store: &MemoryStore) -> String {
    let files = super::people::people_files(store);
    let links: BTreeSet<(String, String)> = super::people::edges(&files);
    let book = crate::people_store::book_from_files(files);
    let mut out = String::from("<h2>People</h2>\n<ul>\n");
    for slug in book.slugs() {
        out.push_str(&format!("<li><code>{}</code></li>\n", clean(slug)));
    }
    out.push_str("</ul>\n<h3>Links</h3>\n<ul>\n");
    for (a, b) in links {
        out.push_str(&format!("<li>{} &mdash; {}</li>\n", clean(&a), clean(&b)));
    }
    out.push_str("</ul>\n");
    out
}

/// Render the palace page.
pub fn render(scope: &CommandScope, generated_at: &str) -> Result<String, String> {
    let store = &scope.store;
    let files = store.committed_files()?;
    let mut body = format!(
        "<h1>Memory palace: {}</h1>\n<p class=\"muted\">Generated {}</p>\n",
        clean(&store.identity),
        clean(generated_at)
    );
    body.push_str(&system_section(&files));
    body.push_str(&index_section(&files));
    body.push_str(&history_section(store));
    body.push_str(&reflection_section(store));
    if scope.config.flag("/people/enabled", false) {
        body.push_str(&people_section(store));
    }
    Ok(format!(
        "<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>Memory palace: {}</title><style>{STYLE}</style></head>\n<body>\n{body}</body></html>\n",
        clean(&store.identity)
    ))
}

fn restrict(path: &Path, mode: u32) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
            .map_err(|error| format!("{}: {error}", path.display()))?;
    }
    #[cfg(not(unix))]
    let _unused = (path, mode);
    Ok(())
}

/// Write the page to `<identity>/viewers/palace-<stamp>.html`.
pub fn write(scope: &CommandScope) -> Result<PathBuf, String> {
    let now = jiff::Timestamp::now();
    let html = render(scope, &now.strftime("%Y-%m-%dT%H:%M:%SZ").to_string())?;
    let viewers = &scope.store.paths.viewers;
    std::fs::create_dir_all(viewers).map_err(|error| format!("{}: {error}", viewers.display()))?;
    restrict(viewers, 0o700)?;
    let path = viewers.join(format!("palace-{}.html", now.strftime("%Y%m%d-%H%M%S")));
    std::fs::write(&path, html).map_err(|error| format!("{}: {error}", path.display()))?;
    restrict(&path, 0o600)?;
    Ok(path)
}

/// Whether the session runs over SSH or inside tmux, where a local opener would not reach the person.
pub fn is_remote(env: &BTreeMap<String, String>) -> bool {
    REMOTE_ENV
        .iter()
        .any(|key| env.get(*key).is_some_and(|value| !value.is_empty()))
}

/// Open `path` with the platform's default handler.
pub fn system_opener(path: &Path) -> Result<(), String> {
    maho_core::utils::open_browser::open_file(path).map_err(|error| error.to_string())
}

/// `/palace` (§3.11).
pub fn palace(
    scope: &CommandScope,
    has_ui: bool,
    env: &BTreeMap<String, String>,
    opener: &dyn Fn(&Path) -> Result<(), String>,
) -> Reply {
    let path = match write(scope) {
        Ok(path) => path,
        Err(error) => return Reply::error(format!("Could not write the palace: {error}")),
    };
    let shown = path.display().to_string();
    if !has_ui || is_remote(env) {
        return Reply::info(format!("Memory palace written to {shown}"));
    }
    match opener(&path) {
        Ok(()) => Reply::info(shown),
        Err(error) => Reply::info(format!(
            "Memory palace written to {shown} (could not open it: {error})"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::scope;
    use super::*;
    use serde_json::json;
    use std::cell::Cell;

    #[test]
    fn the_page_lists_system_files_and_masks_secrets() {
        let dir = tempfile::tempdir().expect("dir");
        let scope = scope(dir.path(), json!({}));
        let token = format!("sk-proj-{}", "Ab3dE5gH7jK9mN1pQ3sT5vW7yZ9bC1dF3hJ5");
        std::fs::create_dir_all(scope.store.paths.repo.join("notes")).expect("notes");
        std::fs::write(
            scope.store.paths.repo.join("notes/release.md"),
            format!("---\ndescription: release steps\n---\nkey {token}\n"),
        )
        .expect("note");
        scope
            .store
            .commit_paths(&["notes/release.md".to_owned()], "notes")
            .expect("commit");
        let opened = Cell::new(0usize);
        let opener = |_: &Path| -> Result<(), String> {
            opened.set(opened.get() + 1);
            Ok(())
        };
        let mut env = BTreeMap::new();
        env.insert("SSH_TTY".to_owned(), "/dev/pts/3".to_owned());
        let reply = palace(&scope, true, &env, &opener);
        assert_eq!(opened.get(), 0, "a remote session never runs the opener");
        let path = reply
            .text
            .strip_prefix("Memory palace written to ")
            .expect("path");
        let path = Path::new(path);
        assert!(path.starts_with(&scope.store.paths.viewers));
        let html = std::fs::read_to_string(path).expect("html");
        for file in scope.store.committed_files().expect("files") {
            if file.path.starts_with("system/") {
                assert!(html.contains(&file.path), "{}", file.path);
            }
        }
        assert!(html.contains("notes/release.md"));
        assert!(!html.contains(&token));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(path).expect("meta").permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn a_local_session_with_ui_runs_the_opener() {
        let dir = tempfile::tempdir().expect("dir");
        let scope = scope(dir.path(), json!({}));
        let opened = Cell::new(0usize);
        let opener = |_: &Path| -> Result<(), String> {
            opened.set(opened.get() + 1);
            Ok(())
        };
        let reply = palace(&scope, true, &BTreeMap::new(), &opener);
        assert_eq!(opened.get(), 1);
        assert!(reply.text.ends_with(".html"));
    }

    #[test]
    fn a_failed_opener_is_reported_with_the_page_it_could_not_open() {
        let dir = tempfile::tempdir().expect("dir");
        let scope = scope(dir.path(), json!({}));
        let opener = |_: &Path| -> Result<(), String> { Err("xdg-open was not found".to_owned()) };
        let reply = palace(&scope, true, &BTreeMap::new(), &opener);
        let path = reply
            .text
            .strip_prefix("Memory palace written to ")
            .and_then(|rest| rest.strip_suffix(" (could not open it: xdg-open was not found)"))
            .expect("the page and the reason");
        assert!(Path::new(path).is_file());
    }
}
