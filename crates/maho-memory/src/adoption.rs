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
    /// Paths the source deleted since the previous adoption and removed here.
    #[serde(default)]
    pub deleted: Vec<String>,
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
    Delete,
    Conflict,
}

/// What adopting `peer` (the source's version, `None` when the source deleted it) does to one
/// path of the adopting store. `base` is the source's version at the previously adopted `HEAD`
/// (`None` on a first adoption or for a path the source added since).
fn decide(
    path: &str,
    base: Option<&str>,
    committed: Option<&str>,
    on_disk: Option<&str>,
    peer: Option<&str>,
) -> Action {
    let Some(peer) = peer else {
        // A deletion applies only where the adopting store still holds the version it adopted.
        return if base.is_some() && on_disk == committed && committed == base {
            Action::Delete
        } else {
            Action::Skip
        };
    };
    // An uncommitted edit in the adopting store belongs to a live session: leave it alone.
    if on_disk != committed {
        return if on_disk == Some(peer) {
            Action::Skip
        } else {
            Action::Conflict
        };
    }
    if committed == Some(peer) {
        return Action::Skip;
    }
    // The adopting store has not touched the file since the base: take the source's version.
    if committed == base {
        return Action::Write(peer.to_owned());
    }
    // The adopting store deleted a file the source has changed since: both sides changed it.
    let Some(local) = committed else {
        return Action::Conflict;
    };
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

fn text_at(store: &MemoryStore, sha: &str, path: &str) -> Option<String> {
    store
        .git(&["show", &format!("{sha}:{path}")])
        .ok()
        .filter(|output| output.success)
        .map(|output| output.text())
}

/// The content paths that differ between `from` and `to` in `store`, or `None` when `from` is no
/// longer a commit there (the store was reset), which makes the caller rescan everything.
fn changed_paths(store: &MemoryStore, from: &str, to: &str) -> Option<Vec<String>> {
    let reachable = store
        .git(&["cat-file", "-e", &format!("{from}^{{commit}}")])
        .is_ok_and(|output| output.success);
    if !reachable {
        return None;
    }
    let listing = store
        .git_ok(
            &store.paths.repo,
            &["diff", "--name-only", "-z", "--no-renames", from, to],
        )
        .ok()?;
    Some(
        listing
            .split('\0')
            .filter(|path| crate::engine::is_content_path(path))
            .map(str::to_owned)
            .collect(),
    )
}

/// Merge the committed content of each existing store in `sources` into `target` (§2.5), skipping
/// sources the ledger already holds at their current `HEAD`. A source adopted before contributes
/// only what changed since the adopted `HEAD`, merged three-way against that version. `date`
/// (`yyyymmdd`) and `machine` name the conflict files. Returns the new ledger entries. The caller
/// has opened `target`.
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
        let local_of = |path: &str| match committed.get(path) {
            Some(Some(content)) => Some(content.clone()),
            Some(None) => target.committed_text(path),
            None => None,
        };
        let previous = ledger
            .iter()
            .rev()
            .find(|entry| entry.source == source.identity)
            .map(|entry| entry.head.clone());
        let (base_head, paths) = match previous
            .as_deref()
            .and_then(|from| changed_paths(&source, from, &head).map(|paths| (from, paths)))
        {
            Some((from, paths)) => (Some(from.to_owned()), paths),
            None => (
                None,
                source
                    .committed_files_at(&head)?
                    .into_iter()
                    .map(|file| file.path)
                    .collect(),
            ),
        };
        let mut entry = LedgerEntry {
            source: source.identity.clone(),
            source_repo: source.paths.repo.to_string_lossy().into_owned(),
            head: head.clone(),
            adopted_at: crate::engine::now_iso(),
            ..LedgerEntry::default()
        };
        let mut written = Vec::new();
        for path in paths {
            let peer = text_at(&source, &head, &path);
            let base = base_head
                .as_deref()
                .and_then(|from| text_at(&source, from, &path));
            let local = local_of(&path);
            let on_disk = std::fs::read_to_string(target.paths.repo.join(&path)).ok();
            match decide(
                &path,
                base.as_deref(),
                local.as_deref(),
                on_disk.as_deref(),
                peer.as_deref(),
            ) {
                Action::Skip => {}
                Action::Write(text) => {
                    write_atomic(&target.paths.repo.join(&path), text.as_bytes())?;
                    entry.merged.push(path.clone());
                    written.push(path);
                }
                Action::Delete => {
                    std::fs::remove_file(target.paths.repo.join(&path))
                        .map_err(|error| format!("{path}: {error}"))?;
                    entry.deleted.push(path.clone());
                    written.push(path);
                }
                Action::Conflict => {
                    let Some(peer) = peer else { continue };
                    let conflict = conflict_path(&target.paths.repo, &path, date, &machine, &peer);
                    if !committed.contains_key(&conflict) {
                        write_atomic(&target.paths.repo.join(&conflict), peer.as_bytes())?;
                        written.push(conflict.clone());
                    }
                    entry.conflicts.push(conflict);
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

/// The marker under a store's `runtime/` naming the canonical origin of the checkouts it served.
pub const ORIGIN_FILE: &str = "origin.json";

#[derive(Debug, Default, Serialize, Deserialize)]
struct OriginMarker {
    canonical: String,
}

fn origin_path(store: &MemoryStore) -> PathBuf {
    store.paths.runtime.join(ORIGIN_FILE)
}

/// The canonical origin recorded for `store`, when one is.
pub fn recorded_origin(store: &MemoryStore) -> Option<String> {
    std::fs::read_to_string(origin_path(store))
        .ok()
        .and_then(|text| serde_json::from_str::<OriginMarker>(&text).ok())
        .map(|marker| marker.canonical)
        .filter(|canonical| !canonical.is_empty())
}

/// Record `canonical` as the origin of an existing `store` unless it already is.
pub fn record_origin(store: &MemoryStore, canonical: &str) {
    if !store.paths.repo.join(".git").is_dir()
        || recorded_origin(store).as_deref() == Some(canonical)
    {
        return;
    }
    let marker = OriginMarker {
        canonical: canonical.to_owned(),
    };
    if let Ok(text) = serde_json::to_string(&marker)
        && let Err(error) = write_atomic(&origin_path(store), text.as_bytes())
    {
        crate::engine::warn(&format!(
            "memory: recording the store origin failed: {error}"
        ));
    }
}

/// Every checkout path git knows for the repository of `cwd`: the main working tree and each
/// linked worktree registered under the common git directory, including a removed worktree whose
/// entry was not pruned yet.
fn checkout_paths(cwd: &Path, probe: &dyn crate::git_layout::GitLayoutProbe) -> Vec<PathBuf> {
    let Some(common) = crate::git_layout::resolve_common_git_dir(cwd, probe) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if common.file_name().is_some_and(|name| name == ".git")
        && let Some(main) = common.parent()
    {
        out.push(main.to_path_buf());
    }
    if let Ok(entries) = std::fs::read_dir(common.join("worktrees")) {
        for entry in entries.flatten() {
            let Some(pointer) = probe.read_text(&entry.path().join("gitdir")) else {
                continue;
            };
            let marker = crate::git_layout::resolve_from(&entry.path(), Path::new(pointer.trim()));
            if let Some(checkout) = marker.parent() {
                out.push(checkout.to_path_buf());
            }
        }
    }
    out
}

/// The path-keyed stores a remote-keyed store of `canonical` adopts: every path-keyed identity of
/// `cwd` and of each checkout git knows for its repository, and every store under `root` whose
/// recorded origin is `canonical` (a store of another checkout path, or of a deleted checkout).
pub fn same_origin_sources(root: &Path, cwd: &Path, canonical: &str, target: &str) -> Vec<String> {
    let probe = crate::engine::FsLayoutProbe;
    let mut out: Vec<String> = Vec::new();
    let mut push = |identity: String| {
        if identity != target && !out.contains(&identity) {
            out.push(identity);
        }
    };
    for identity in crate::engine::path_keyed_identities(cwd, &probe) {
        push(identity);
    }
    for checkout in checkout_paths(cwd, &probe) {
        for identity in crate::engine::path_keyed_identities(&checkout, &probe) {
            push(identity);
        }
    }
    let agents = root.join(crate::identity_layout::AGENTS_DIRNAME);
    if let Ok(entries) = std::fs::read_dir(&agents) {
        for entry in entries.flatten() {
            let identity = entry.file_name().to_string_lossy().into_owned();
            if recorded_origin(&MemoryStore::new(root, &identity)).as_deref() == Some(canonical) {
                push(identity);
            }
        }
    }
    out
}

/// Record `cwd`'s canonical origin on its path-keyed stores and on `target`, then, when `target`
/// is the remote-keyed identity `cwd` uses under `view`, adopt every same-origin path-keyed store
/// into it. A failure is reported and never fails the caller.
pub fn adopt_for_cwd(root: &Path, view: &serde_json::Value, cwd: &Path, target: &MemoryStore) {
    let probe = crate::engine::FsLayoutProbe;
    let Some(key) = crate::remote_identity::remote_key(cwd, &probe) else {
        return;
    };
    for identity in crate::engine::path_keyed_identities(cwd, &probe) {
        record_origin(&MemoryStore::new(root, &identity), &key.canonical);
    }
    record_origin(target, &key.canonical);
    if crate::engine::remote_identity_with(view, cwd, &probe).as_deref() != Some(&target.identity) {
        return;
    }
    let sources = same_origin_sources(root, cwd, &key.canonical, &target.identity);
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
            decide(
                "notes/facts/a.md",
                None,
                Some("x\n"),
                Some("x\ny\n"),
                Some("z\n")
            ),
            Action::Conflict
        ));
        assert!(matches!(
            decide("notes/a.md", None, None, Some("draft\n"), Some("peer\n")),
            Action::Conflict
        ));
        assert!(matches!(
            decide("notes/a.md", None, None, Some("peer\n"), Some("peer\n")),
            Action::Skip
        ));
        assert!(matches!(
            decide("notes/a.md", Some("b\n"), Some("b\n"), Some("b\ny\n"), None),
            Action::Skip
        ));
    }

    #[test]
    fn three_way_rules_follow_the_base() {
        // Untouched since the base: take the source's change, or its deletion.
        assert!(matches!(
            decide("notes/a.md", Some("b\n"), Some("b\n"), Some("b\n"), Some("p\n")),
            Action::Write(text) if text == "p\n"
        ));
        assert!(matches!(
            decide("notes/a.md", Some("b\n"), Some("b\n"), Some("b\n"), None),
            Action::Delete
        ));
        // Changed here since the base: a source deletion keeps the local file.
        assert!(matches!(
            decide("notes/a.md", Some("b\n"), Some("l\n"), Some("l\n"), None),
            Action::Skip
        ));
        // Deleted here, changed there: both sides changed it.
        assert!(matches!(
            decide("notes/a.md", Some("b\n"), None, None, Some("p\n")),
            Action::Conflict
        ));
        // Changed on both sides.
        assert!(matches!(
            decide(
                "notes/a.md",
                Some("b\n"),
                Some("l\n"),
                Some("l\n"),
                Some("p\n")
            ),
            Action::Conflict
        ));
    }

    fn commit_changes(store: &MemoryStore, changes: &[(&str, Option<&str>)]) {
        let guard = store.writer_lock("test").expect("lock");
        let mut paths = Vec::new();
        for (path, text) in changes {
            let file = store.paths.repo.join(path);
            match text {
                Some(text) => write_atomic(&file, text.as_bytes()).expect("write"),
                None => std::fs::remove_file(&file).expect("remove"),
            }
            paths.push((*path).to_owned());
        }
        store.commit_paths(&paths, "test: change").expect("commit");
        drop(guard);
    }

    fn conflict_files(store: &MemoryStore) -> Vec<String> {
        tree(store)
            .into_iter()
            .filter(|path| path.contains(".sync-conflict-"))
            .collect()
    }

    #[test]
    fn re_adoption_merges_only_what_the_source_changed_since() {
        if !crate::engine::git_available() {
            return;
        }
        let root = tempfile::tempdir().expect("root");
        let note = |body: &str| format!("---\ndescription: n\n---\n{body}\n");
        let old = store_with(
            root.path(),
            "app-1111aaaa",
            &[
                ("notes/gone.md", &note("to delete here")),
                ("notes/edit.md", &note("to edit here")),
                ("notes/both.md", &note("base")),
                ("notes/dropped.md", &note("source drops it")),
            ],
        );
        let target = MemoryStore::new(root.path(), "app-2222bbbb");
        target.open().expect("open");
        let sources = vec!["app-1111aaaa".to_owned()];
        adopt(root.path(), &target, &sources, "20261221", "m").expect("first");
        assert!(conflict_files(&target).is_empty());

        // The new store deletes one file, edits another and changes a third; the old store gains a
        // commit that touches an unrelated file, changes the third, and deletes a fourth.
        commit_changes(
            &target,
            &[
                ("notes/gone.md", None),
                ("notes/edit.md", Some(&note("edited here"))),
                ("notes/both.md", Some(&note("changed here"))),
            ],
        );
        commit_changes(
            &old,
            &[
                ("notes/new-there.md", Some(&note("new there"))),
                ("notes/both.md", Some(&note("changed there"))),
                ("notes/dropped.md", None),
            ],
        );
        let entries = adopt(root.path(), &target, &sources, "20261221", "m").expect("again");
        assert_eq!(entries.len(), 1);
        assert_eq!(target.committed_text("notes/gone.md"), None);
        assert_eq!(
            target.committed_text("notes/edit.md"),
            Some(note("edited here"))
        );
        assert_eq!(
            target.committed_text("notes/new-there.md"),
            Some(note("new there"))
        );
        assert_eq!(target.committed_text("notes/dropped.md"), None);
        assert_eq!(entries[0].deleted, vec!["notes/dropped.md".to_owned()]);
        // Only the file both sides changed yields a conflict copy, and the local version stays.
        assert_eq!(
            target.committed_text("notes/both.md"),
            Some(note("changed here"))
        );
        let conflicts = conflict_files(&target);
        assert_eq!(
            conflicts,
            vec!["notes/both.md.sync-conflict-20261221-m.md".to_owned()]
        );
        assert_eq!(
            target.committed_text(&conflicts[0]),
            Some(note("changed there"))
        );
        // The old store keeps every commit and file it had.
        assert!(old.paths.repo.join("notes/gone.md").is_file());
    }

    #[test]
    fn stores_of_other_checkouts_with_the_same_origin_are_adopted() {
        if !crate::engine::git_available() {
            return;
        }
        let root = tempfile::tempdir().expect("root");
        let work = tempfile::tempdir().expect("work");
        let init = |dir: &Path, origin: &str| {
            std::fs::create_dir_all(dir).expect("dir");
            for args in [vec!["init", "-q"], vec!["remote", "add", "origin", origin]] {
                let status = std::process::Command::new("git")
                    .args(&args)
                    .current_dir(dir)
                    .status()
                    .expect("git");
                assert!(status.success(), "git {args:?}");
            }
        };
        let here = work.path().join("here").join("app");
        let elsewhere = work.path().join("elsewhere").join("app-copy");
        let deleted = work.path().join("deleted").join("app");
        let unrelated = work.path().join("other").join("app");
        init(&here, "git@example.com:team/app.git");
        init(&elsewhere, "https://example.com/team/app");
        init(&deleted, "ssh://git@example.com/team/app.git");
        init(&unrelated, "git@example.com:team/other.git");
        let probe = crate::engine::FsLayoutProbe;
        let unset = serde_json::json!({"memory": {}});
        let make = |cwd: &Path, fact: &str| {
            let identity = crate::engine::derive_identity(cwd, &probe);
            let store = store_with(
                root.path(),
                &identity,
                &[(
                    "notes/facts/f.md",
                    &format!("---\ndescription: f\n---\n- {fact}\n"),
                )],
            );
            // An earlier session in that checkout recorded its origin on the store.
            let path_view = serde_json::json!({"memory": {"auto_identity": "path"}});
            adopt_for_cwd(root.path(), &path_view, cwd, &store);
            store
        };
        make(&elsewhere, "from elsewhere");
        make(&deleted, "from a deleted checkout");
        make(&unrelated, "from another repository");
        std::fs::remove_dir_all(&deleted).expect("delete checkout");

        let identity = crate::engine::identity_for(&unset, &here);
        assert_eq!(identity, crate::engine::identity_for(&unset, &elsewhere));
        let target = MemoryStore::new(root.path(), &identity);
        target.open().expect("open");
        adopt_for_cwd(root.path(), &unset, &here, &target);
        let fact = target.committed_text("notes/facts/f.md").expect("fact");
        assert!(fact.contains("- from elsewhere"), "{fact}");
        assert!(fact.contains("- from a deleted checkout"), "{fact}");
        assert!(!fact.contains("another repository"), "{fact}");
        assert_eq!(read_ledger(&target).len(), 2);
    }
}
