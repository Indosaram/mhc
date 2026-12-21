//! Adoption of path-keyed stores into a remote-keyed identity.
//!
//! Spec: `docs/cleanroom/specs/memory-engine.md` §2.5. When a session first uses a remote-keyed
//! identity, the stores this checkout had under the earlier path-keyed identities hold its memory.
//! Their committed content is merged into the remote-keyed store and each adoption is recorded in
//! a ledger, so a store is merged again only after it gains commits. The old stores are only read,
//! never changed or deleted.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::engine::{MemoryStore, safe_form, write_atomic};

pub const LEDGER_FILE: &str = "adoptions.json";

/// One adoption of one source store at one commit.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerEntry {
    pub source: String,
    pub source_repo: String,
    pub head: String,
    pub adopted_at: String,
    /// Paths written into the adopting store (copied or unioned).
    pub merged: Vec<String>,
    /// `.sync-conflict-` files written for paths both stores changed.
    pub conflicts: Vec<String>,
}

pub fn ledger_path(store: &MemoryStore) -> PathBuf {
    store.paths.runtime.join(LEDGER_FILE)
}

/// Every adoption `store` has recorded, oldest first.
pub fn read_ledger(store: &MemoryStore) -> Vec<LedgerEntry> {
    std::fs::read_to_string(ledger_path(store))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// Whether `path` is an append-style file whose concurrent changes are unioned: a fact note, the
/// self-observations log, or a people card.
pub fn is_union_path(path: &str) -> bool {
    let fact = path
        .strip_prefix("notes/facts/")
        .is_some_and(|rest| !rest.contains('/') && rest.ends_with(".md"));
    let person = path.strip_prefix("people/").is_some_and(|rest| {
        rest.split_once('/').is_some_and(|(slug, file)| {
            !slug.is_empty() && !file.contains('/') && file.ends_with(".md")
        })
    });
    fact || person || path == "reference/self/observations.md"
}

/// The frontmatter block (with its closing fence) and the body of a Markdown file.
fn split_frontmatter(text: &str) -> (&str, &str) {
    if let Some(rest) = text.strip_prefix("---\n") {
        if let Some(end) = rest.find("\n---\n") {
            let cut = 4 + end + 5;
            return (&text[..cut], &text[cut..]);
        }
        if let Some(stripped) = rest.strip_suffix("\n---") {
            return (&text[..4 + stripped.len() + 4], "");
        }
    }
    ("", text)
}

/// `local` followed by every non-blank body line of `peer` that `local` does not already carry,
/// in `peer`'s order. `local`'s frontmatter is kept.
pub fn union_text(local: &str, peer: &str) -> String {
    let present: std::collections::BTreeSet<&str> = local.lines().map(str::trim_end).collect();
    let (_, peer_body) = split_frontmatter(peer);
    let mut added: Vec<&str> = Vec::new();
    for line in peer_body.lines().map(str::trim_end) {
        if !line.trim().is_empty() && !present.contains(line) && !added.contains(&line) {
            added.push(line);
        }
    }
    if added.is_empty() {
        return local.to_owned();
    }
    let mut out = local.trim_end_matches('\n').to_owned();
    if !out.is_empty() {
        out.push_str("\n\n");
    }
    out.push_str(&added.join("\n"));
    out.push('\n');
    out
}

/// The `.sync-conflict-` sibling of `path` that does not exist yet or already holds `content`.
fn conflict_path(repo: &Path, path: &str, date: &str, machine: &str, content: &str) -> String {
    let base = format!("{path}.sync-conflict-{date}-{machine}");
    let mut n = 1;
    loop {
        let candidate = if n == 1 {
            format!("{base}.md")
        } else {
            format!("{base}-{n}.md")
        };
        match std::fs::read_to_string(repo.join(&candidate)) {
            Err(_) => return candidate,
            Ok(existing) if existing == content => return candidate,
            Ok(_) => n += 1,
        }
    }
}

enum Action {
    Skip,
    Write(String),
    Conflict,
}

fn decide(path: &str, committed: Option<&str>, on_disk: Option<&str>, peer: &str) -> Action {
    // An uncommitted edit in the adopting store belongs to a live session: leave it alone.
    if on_disk != committed {
        return if on_disk == Some(peer) {
            Action::Skip
        } else {
            Action::Conflict
        };
    }
    let Some(local) = committed else {
        return Action::Write(peer.to_owned());
    };
    if local == peer {
        return Action::Skip;
    }
    // A file the new store still has exactly as seeded carries nothing of its own.
    let seeded = crate::seeds::default_seed_files()
        .into_iter()
        .any(|seed| seed.relative_path == path && seed.content == local);
    if seeded {
        return Action::Write(peer.to_owned());
    }
    if is_union_path(path) {
        let merged = union_text(local, peer);
        return if merged == local {
            Action::Skip
        } else {
            Action::Write(merged)
        };
    }
    Action::Conflict
}

/// Merge the committed content of each existing store in `sources` into `target` (§2.5), skipping
/// sources the ledger already holds at their current `HEAD`. `date` (`yyyymmdd`) and `machine` name
/// the conflict files. Returns the new ledger entries. The caller has opened `target`.
pub fn adopt(
    root: &Path,
    target: &MemoryStore,
    sources: &[String],
    date: &str,
    machine: &str,
) -> Result<Vec<LedgerEntry>, String> {
    let mut ledger = read_ledger(target);
    let pending: Vec<(MemoryStore, String)> = sources
        .iter()
        .filter(|source| **source != target.identity)
        .map(|source| MemoryStore::new(root, source))
        .filter(|store| store.paths.repo.join(".git").is_dir())
        .filter_map(|store| store.head().map(|head| (store, head)))
        .filter(|(store, head)| {
            !ledger
                .iter()
                .any(|entry| entry.source == store.identity && entry.head == *head)
        })
        .collect();
    if pending.is_empty() {
        return Ok(Vec::new());
    }
    let machine = safe_form(machine);
    let _writer = target.writer_lock("memory-adopt")?;
    let mut entries = Vec::new();
    for (source, head) in pending {
        let committed: BTreeMap<String, Option<String>> = target
            .committed_files()?
            .into_iter()
            .map(|file| (file.path, file.content))
            .collect();
        let mut entry = LedgerEntry {
            source: source.identity.clone(),
            source_repo: source.paths.repo.to_string_lossy().into_owned(),
            head: head.clone(),
            adopted_at: crate::engine::now_iso(),
            ..LedgerEntry::default()
        };
        let mut written = Vec::new();
        for file in source.committed_files_at(&head)? {
            let peer = match file.content {
                Some(content) => content,
                None => source.git_ok(
                    &source.paths.repo,
                    &["show", &format!("{head}:{}", file.path)],
                )?,
            };
            let local = committed.get(&file.path).cloned().flatten();
            let on_disk = std::fs::read_to_string(target.paths.repo.join(&file.path)).ok();
            match decide(&file.path, local.as_deref(), on_disk.as_deref(), &peer) {
                Action::Skip => {}
                Action::Write(text) => {
                    write_atomic(&target.paths.repo.join(&file.path), text.as_bytes())?;
                    entry.merged.push(file.path.clone());
                    written.push(file.path);
                }
                Action::Conflict => {
                    let path = conflict_path(&target.paths.repo, &file.path, date, &machine, &peer);
                    if !committed.contains_key(&path) {
                        write_atomic(&target.paths.repo.join(&path), peer.as_bytes())?;
                        written.push(path.clone());
                    }
                    entry.conflicts.push(path);
                }
            }
        }
        let short: String = head.chars().take(12).collect();
        target.commit_paths(
            &written,
            &format!("chore(adopt): merge {} at {short}", source.identity),
        )?;
        if !entry.conflicts.is_empty() {
            crate::engine::warn(&format!(
                "memory: adopting {} into {} kept {} conflicting file(s) as .sync-conflict- copies",
                source.identity,
                target.identity,
                entry.conflicts.len()
            ));
        }
        ledger.push(entry.clone());
        write_atomic(
            &ledger_path(target),
            serde_json::to_string_pretty(&ledger)
                .map_err(|error| error.to_string())?
                .as_bytes(),
        )?;
        entries.push(entry);
    }
    Ok(entries)
}

/// Adopt the path-keyed stores of `cwd` into `target` when `target` is the remote-keyed identity
/// `cwd` uses under `view`; a failure is reported and never fails the caller.
pub fn adopt_for_cwd(root: &Path, view: &serde_json::Value, cwd: &Path, target: &MemoryStore) {
    let probe = crate::engine::FsLayoutProbe;
    if crate::engine::remote_identity_with(view, cwd, &probe).as_deref() != Some(&target.identity) {
        return;
    }
    let sources = crate::engine::path_keyed_identities(cwd, &probe);
    let date = chrono::Utc::now().format("%Y%m%d").to_string();
    if let Err(error) = adopt(
        root,
        target,
        &sources,
        &date,
        &crate::host_identity::hostname(),
    ) {
        crate::engine::warn(&format!(
            "memory: adopting path-keyed stores failed: {error}"
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn union_paths_are_the_append_style_files() {
        for path in [
            "notes/facts/a.md",
            "reference/self/observations.md",
            "people/ann/card.md",
            "people/ann/observations.md",
        ] {
            assert!(is_union_path(path), "{path}");
        }
        for path in [
            "notes/a.md",
            "notes/facts/x/y.md",
            "system/persona.md",
            "people/card.md",
        ] {
            assert!(!is_union_path(path), "{path}");
        }
    }

    #[test]
    fn union_keeps_local_and_appends_new_peer_lines_once() {
        let local = "---\ndescription: local\n---\n- a\n- b\n";
        let peer = "---\ndescription: peer\n---\n- b\n- c\n\n- c\n- d\n";
        assert_eq!(
            union_text(local, peer),
            "---\ndescription: local\n---\n- a\n- b\n\n- c\n- d\n"
        );
        assert_eq!(union_text(local, local), local);
    }

    fn store_with(root: &Path, identity: &str, files: &[(&str, &str)]) -> MemoryStore {
        let store = MemoryStore::new(root, identity);
        store.open().expect("open");
        let guard = store.writer_lock("test").expect("lock");
        let mut paths = Vec::new();
        for (path, text) in files {
            write_atomic(&store.paths.repo.join(path), text.as_bytes()).expect("write");
            paths.push((*path).to_owned());
        }
        store.commit_paths(&paths, "test: content").expect("commit");
        drop(guard);
        store
    }

    fn tree(store: &MemoryStore) -> Vec<String> {
        let mut paths: Vec<String> = store
            .committed_files()
            .expect("files")
            .into_iter()
            .map(|file| file.path)
            .collect();
        paths.sort();
        paths
    }

    #[test]
    fn adoption_merges_path_keyed_stores_and_keeps_them() {
        if !crate::engine::git_available() {
            return;
        }
        let root = tempfile::tempdir().expect("root");
        let old = store_with(
            root.path(),
            "app-1111aaaa",
            &[
                ("notes/facts/a.md", "---\ndescription: a\n---\n- old fact\n"),
                ("notes/only-old.md", "---\ndescription: o\n---\nold note\n"),
                ("notes/both.md", "---\ndescription: b\n---\nold version\n"),
            ],
        );
        let old_head = old.head().expect("head");
        let old_tree = tree(&old);
        let target = store_with(
            root.path(),
            "app-2222bbbb",
            &[
                ("notes/facts/a.md", "---\ndescription: a\n---\n- new fact\n"),
                ("notes/both.md", "---\ndescription: b\n---\nnew version\n"),
            ],
        );
        let sources = vec![
            "app-1111aaaa".to_owned(),
            "app-2222bbbb".to_owned(),
            "missing-0000".to_owned(),
        ];
        let entries = adopt(root.path(), &target, &sources, "20261221", "Box One").expect("adopt");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].source, "app-1111aaaa");
        assert_eq!(entries[0].head, old_head);
        let fact = target.committed_text("notes/facts/a.md").expect("fact");
        assert!(
            fact.contains("- new fact") && fact.contains("- old fact"),
            "{fact}"
        );
        assert_eq!(
            target.committed_text("notes/only-old.md").as_deref(),
            Some("---\ndescription: o\n---\nold note\n")
        );
        assert_eq!(
            target.committed_text("notes/both.md").as_deref(),
            Some("---\ndescription: b\n---\nnew version\n")
        );
        let conflict = "notes/both.md.sync-conflict-20261221-box-one.md";
        assert_eq!(entries[0].conflicts, vec![conflict.to_owned()]);
        assert_eq!(
            target.committed_text(conflict).as_deref(),
            Some("---\ndescription: b\n---\nold version\n")
        );
        assert_eq!(read_ledger(&target), entries);
        // The old store is untouched and still on disk.
        assert_eq!(old.head().as_deref(), Some(old_head.as_str()));
        assert_eq!(tree(&old), old_tree);
        assert!(old.paths.repo.is_dir());
        // A second run at the same source HEAD does nothing.
        let head = target.head();
        assert!(
            adopt(root.path(), &target, &sources, "20261221", "Box One")
                .expect("again")
                .is_empty()
        );
        assert_eq!(target.head(), head);
    }

    #[test]
    fn adoption_leaves_a_dirty_file_in_place() {
        if !crate::engine::git_available() {
            return;
        }
        let root = tempfile::tempdir().expect("root");
        store_with(
            root.path(),
            "app-1111aaaa",
            &[("notes/facts/a.md", "---\ndescription: a\n---\n- old\n")],
        );
        let target = store_with(
            root.path(),
            "app-2222bbbb",
            &[("notes/facts/a.md", "---\ndescription: a\n---\n- new\n")],
        );
        let dirty = "---\ndescription: a\n---\n- new\n- typing\n";
        std::fs::write(target.paths.repo.join("notes/facts/a.md"), dirty).expect("dirty");
        let entries = adopt(
            root.path(),
            &target,
            &["app-1111aaaa".to_owned()],
            "20261221",
            "m",
        )
        .expect("adopt");
        assert_eq!(
            std::fs::read_to_string(target.paths.repo.join("notes/facts/a.md")).expect("read"),
            dirty
        );
        assert_eq!(
            entries[0].conflicts,
            vec!["notes/facts/a.md.sync-conflict-20261221-m.md".to_owned()]
        );
    }

    #[test]
    fn an_unchanged_seed_file_takes_the_adopted_version() {
        if !crate::engine::git_available() {
            return;
        }
        let root = tempfile::tempdir().expect("root");
        store_with(
            root.path(),
            "app-1111aaaa",
            &[(
                "system/persona.md",
                "---\ndescription: mine\n---\nI evolved.\n",
            )],
        );
        let target = MemoryStore::new(root.path(), "app-2222bbbb");
        target.open().expect("open");
        let entries = adopt(
            root.path(),
            &target,
            &["app-1111aaaa".to_owned()],
            "20261221",
            "m",
        )
        .expect("adopt");
        assert!(entries[0].conflicts.is_empty());
        assert_eq!(
            target.committed_text("system/persona.md").as_deref(),
            Some("---\ndescription: mine\n---\nI evolved.\n")
        );
    }

    #[test]
    fn a_remote_keyed_session_adopts_its_checkouts_path_keyed_store() {
        if !crate::engine::git_available() {
            return;
        }
        let root = tempfile::tempdir().expect("root");
        let work = tempfile::tempdir().expect("work");
        let checkout = work.path().join("app");
        std::fs::create_dir_all(&checkout).expect("checkout");
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(&checkout)
                .status()
                .expect("git");
            assert!(status.success(), "git {args:?}");
        };
        git(&["init", "-q"]);
        git(&["remote", "add", "origin", "git@example.com:team/app.git"]);
        let probe = crate::engine::FsLayoutProbe;
        let legacy = crate::engine::derive_identity(&checkout, &probe);
        let old = store_with(
            root.path(),
            &legacy,
            &[(
                "notes/facts/team.md",
                "---\ndescription: t\n---\n- legacy fact\n",
            )],
        );
        let unset = serde_json::json!({"memory": {}});
        let identity = crate::engine::identity_for(&unset, &checkout);
        assert_ne!(identity, legacy);
        let target = MemoryStore::new(root.path(), &identity);
        target.open().expect("open");
        adopt_for_cwd(root.path(), &unset, &checkout, &target);
        assert!(
            target
                .committed_text("notes/facts/team.md")
                .is_some_and(|text| text.contains("- legacy fact"))
        );
        assert_eq!(read_ledger(&target)[0].source, legacy);
        assert!(old.paths.repo.join("notes/facts/team.md").is_file());

        // An explicit path mode is not remote-keyed and adopts nothing.
        let path_view = serde_json::json!({"memory": {"auto_identity": "path"}});
        let other = MemoryStore::new(root.path(), "elsewhere-00000000");
        other.open().expect("open");
        adopt_for_cwd(root.path(), &path_view, &checkout, &other);
        assert!(read_ledger(&other).is_empty());
    }

    #[test]
    fn an_uncommitted_local_edit_is_never_overwritten() {
        assert!(matches!(
            decide("notes/facts/a.md", Some("x\n"), Some("x\ny\n"), "z\n"),
            Action::Conflict
        ));
        assert!(matches!(
            decide("notes/a.md", None, Some("draft\n"), "peer\n"),
            Action::Conflict
        ));
        assert!(matches!(
            decide("notes/a.md", None, Some("peer\n"), "peer\n"),
            Action::Skip
        ));
    }
}
