//! The memory status the side panel shows (`docs/cleanroom/specs/tool-integrations.md` §8): the
//! identity of the session's store and a few cheap rows (store state, queued and failed fact
//! batches, pending recall items), read with directory listings and at most one `git status`.

use crate::engine::{MemoryStore, git_available, identity_for, lane_child};
use crate::facts_queue::Failures;
use crate::identity_layout::resolve_memory_root;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::OnceLock;

const QUEUE_BOOKKEEPING_FILES: [&str; 3] = ["consumed.json", "failures.json", "claims.json"];

/// The identity and the status rows of one memory store.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PanelStatus {
    pub identity: String,
    pub rows: Vec<String>,
}

fn count_files(dir: &Path, keep: impl Fn(&str) -> bool) -> usize {
    std::fs::read_dir(dir).map_or(0, |entries| {
        entries
            .filter_map(Result::ok)
            .filter(|entry| entry.path().is_file())
            .filter(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                !name.starts_with('.') && keep(&name)
            })
            .count()
    })
}

/// The panel status of the store `cwd` resolves to under `root`, or `None` when memory is
/// disabled in `view` or this process is a memory lane child. Assumes git is available.
pub fn panel_status_at(
    root: &Path,
    view: &Value,
    cwd: &Path,
    env: &BTreeMap<String, String>,
) -> Option<PanelStatus> {
    let enabled = view
        .pointer("/memory/enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if !enabled || lane_child(env) {
        return None;
    }
    let identity = identity_for(view, cwd);
    let store = MemoryStore::new(root, &identity);
    let mut rows = Vec::new();
    if store.paths.repo.join(".git").exists() {
        let head = store.head().map_or_else(
            || "no commits".to_owned(),
            |sha| sha.chars().take(8).collect(),
        );
        let dirty = store
            .status_in(&store.paths.repo, &[])
            .map_or(0, |entries| entries.len());
        rows.push(format!("HEAD {head} · {dirty} uncommitted"));
    } else {
        rows.push("store not created yet".to_owned());
    }
    let queued = count_files(&store.paths.facts_queue, |name| {
        name.ends_with(".json") && !QUEUE_BOOKKEEPING_FILES.contains(&name)
    });
    if queued > 0 {
        rows.push(format!("{queued} fact batches queued"));
    }
    let failed = std::fs::read_to_string(store.paths.facts_queue.join("failures.json"))
        .ok()
        .and_then(|raw| Failures::parse(&raw).ok())
        .map_or(0, |failures| failures.entries.len());
    if failed > 0 {
        rows.push(format!("{failed} fact batches failed or parked"));
    }
    let recall = count_files(&store.paths.recall_pending, |_| true);
    if recall > 0 {
        rows.push(format!("{recall} recall items pending"));
    }
    Some(PanelStatus { identity, rows })
}

/// The panel status for a session in `cwd`: config, memory root and environment of this process.
/// `None` when memory is off, git is unavailable or this is a memory lane child.
pub fn panel_status(cwd: &Path) -> Option<PanelStatus> {
    static GIT: OnceLock<bool> = OnceLock::new();
    if !*GIT.get_or_init(git_available) {
        return None;
    }
    let env = maho_config::process_env();
    let loaded = maho_config::load_native(cwd, &env);
    let env: BTreeMap<String, String> = env.into_iter().collect();
    let root = resolve_memory_root(&env, cwd);
    panel_status_at(&root, &loaded.view, cwd, &env)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn disabled_memory_has_no_status() {
        let dir = tempfile::tempdir().unwrap();
        let view = json!({"memory": {"enabled": false}});
        assert_eq!(
            panel_status_at(dir.path(), &view, dir.path(), &BTreeMap::new()),
            None
        );
    }

    #[test]
    fn an_initialised_store_reports_its_identity_and_queued_batches() {
        // given a memory root with an initialised repo and two pending batch files
        let root = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let view = json!({});
        let identity = identity_for(&view, cwd.path());
        let store = MemoryStore::new(root.path(), &identity);
        std::fs::create_dir_all(&store.paths.repo).unwrap();
        let init = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&store.paths.repo)
            .status()
            .unwrap();
        assert!(init.success());
        std::fs::create_dir_all(&store.paths.facts_queue).unwrap();
        for name in ["1-a-x.json", "2-b-y.json", "consumed.json", "claims.json"] {
            std::fs::write(store.paths.facts_queue.join(name), "{}").unwrap();
        }
        // when the panel status is read
        let status = panel_status_at(root.path(), &view, cwd.path(), &BTreeMap::new()).unwrap();
        // then the identity matches and two batches are queued
        assert_eq!(status.identity, identity);
        assert!(status.rows[0].starts_with("HEAD no commits"));
        assert!(status.rows.iter().any(|row| row == "2 fact batches queued"));
    }
}
