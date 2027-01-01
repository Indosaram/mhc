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

use crate::engine::{MemoryStore, OnDisk, read_if_there, safe_form, write_atomic};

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
    /// Paths that could not be read this time; the base stays where it was so they are retried.
    #[serde(default)]
    pub skipped: Vec<String>,
    /// The source's content blob id per path at `head`, recorded only when every path merged:
    /// the per-path base of a later adoption when the adopted base commit is gone.
    #[serde(default)]
    pub blobs: BTreeMap<String, String>,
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
    union_text_from(None, local, peer)
}

/// [`union_text`] three-way: a line `base` already had is one `local` removed on purpose, so only
/// the lines `peer` added since `base` are appended. `None` behaves as [`union_text`].
pub fn union_text_from(base: Option<&str>, local: &str, peer: &str) -> String {
    let present: std::collections::BTreeSet<&str> = local.lines().map(str::trim_end).collect();
    let known: std::collections::BTreeSet<&str> = base
        .map(|base| base.lines().map(str::trim_end).collect())
        .unwrap_or_default();
    let (_, peer_body) = split_frontmatter(peer);
    let mut added: Vec<&str> = Vec::new();
    for line in peer_body.lines().map(str::trim_end) {
        if !line.trim().is_empty()
            && !present.contains(line)
            && !known.contains(line)
            && !added.contains(&line)
        {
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

/// The `.sync-conflict-` sibling of `path` that does not exist yet or already holds `content`. One
/// that exists and cannot be read is somebody's file: the next number is taken.
pub(crate) fn conflict_path(
    repo: &Path,
    path: &str,
    date: &str,
    machine: &str,
    content: &[u8],
) -> String {
    let base = format!("{path}.sync-conflict-{date}-{machine}");
    let mut n = 1;
    loop {
        let candidate = if n == 1 {
            format!("{base}.md")
        } else {
            format!("{base}-{n}.md")
        };
        match std::fs::read(repo.join(&candidate)) {
            Ok(existing) if existing == content => return candidate,
            Err(_) if repo.join(&candidate).symlink_metadata().is_err() => return candidate,
            _ => n += 1,
        }
    }
}

enum Action {
    Skip,
    Write(String),
    /// Write the source's bytes as they are.
    Copy,
    Delete,
    Conflict,
}

/// The identities each path of `store` got content from by adoption, directly or through an adopted
/// store, read from its adoption commits: the ledger can be lost, the history that holds the
/// content cannot. A path only a conflict copy was written for counts too.
pub(crate) fn adopted_from(
    root: &Path,
    store: &MemoryStore,
) -> Result<BTreeMap<String, std::collections::BTreeSet<String>>, String> {
    let mut visited = std::collections::BTreeSet::new();
    adopted_through(root, store, &mut visited)
}

fn adopted_through(
    root: &Path,
    store: &MemoryStore,
    visited: &mut std::collections::BTreeSet<String>,
) -> Result<BTreeMap<String, std::collections::BTreeSet<String>>, String> {
    let mut out: BTreeMap<String, std::collections::BTreeSet<String>> = BTreeMap::new();
    if !visited.insert(store.identity.clone()) {
        return Ok(out);
    }
    let log = store.git_ok(
        &store.paths.repo,
        &[
            "log",
            "-z",
            "--no-renames",
            "--name-only",
            "--fixed-strings",
            "--grep=chore(adopt): merge ",
            "--format=%x1e%s",
        ],
    )?;
    let mut sources = std::collections::BTreeSet::new();
    for commit in log.split('\u{1e}') {
        let mut fields = commit.split(['\0', '\n']).filter(|field| !field.is_empty());
        let Some((source, _)) = fields
            .next()
            .and_then(|subject| subject.strip_prefix("chore(adopt): merge "))
            .and_then(|rest| rest.rsplit_once(" at "))
        else {
            continue;
        };
        sources.insert(source.to_owned());
        for path in fields {
            let path = path
                .split_once(".sync-conflict-")
                .map_or(path, |(of, _)| of);
            out.entry(path.to_owned())
                .or_default()
                .insert(source.to_owned());
        }
    }
    for source in sources {
        let nested = MemoryStore::new(root, &source);
        if !nested.paths.repo.join(".git").is_dir() || nested.head().is_none() {
            continue;
        }
        for (path, origins) in adopted_through(root, &nested, visited)? {
            if let Some(known) = out.get_mut(&path) {
                known.extend(origins);
            }
        }
    }
    // Only a cycle is cut: another store that adopted the same source reads it again.
    visited.remove(&store.identity);
    Ok(out)
}

/// What adopting `peer` (the source's version, `None` when the source deleted it) does to one
/// path of the adopting store. `base` is the source's version at the previously adopted `HEAD`
/// (`None` on a first adoption or for a path the source added since).
fn decide(
    path: &str,
    base: Option<&str>,
    committed: Option<&str>,
    on_disk: impl Into<OnDisk>,
    peer: Option<&str>,
) -> Action {
    let on_disk = on_disk.into();
    let Some(peer) = peer else {
        // A deletion applies only where the adopting store still holds the version it adopted.
        return if base.is_some() && on_disk.is(committed) && committed == base {
            Action::Delete
        } else {
            Action::Skip
        };
    };
    // The source has not changed the file since the base: whatever this store did to it stands.
    if base == Some(peer) {
        return Action::Skip;
    }
    // An uncommitted edit in the adopting store belongs to a live session: leave it alone.
    if !on_disk.is(committed) {
        return if on_disk.is(Some(peer)) {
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
        let merged = union_text_from(base, local, peer);
        return if merged == local {
            Action::Skip
        } else {
            Action::Write(merged)
        };
    }
    Action::Conflict
}

/// What adopting a path does when no base version can be read (§2.5): never a deletion and never
/// an overwrite that could drop content only this store has.
fn decide_without_base(
    path: &str,
    merged_before: bool,
    committed: Option<&str>,
    on_disk: impl Into<OnDisk>,
    peer: Option<&str>,
) -> Action {
    let on_disk = on_disk.into();
    let Some(peer) = peer else {
        return Action::Skip;
    };
    if !on_disk.is(committed) {
        return if on_disk.is(Some(peer)) {
            Action::Skip
        } else {
            Action::Conflict
        };
    }
    match committed {
        None if merged_before => Action::Skip,
        None => Action::Write(peer.to_owned()),
        Some(local) if local == peer => Action::Skip,
        Some(local) => decide(path, None, Some(local), Some(local), Some(peer)),
    }
}

/// The text of `path` at commit `sha` of `store`: `Ok(None)` only when the commit's tree has no
/// such path, `Err` when git cannot answer (a missing object, a failed command), so a lookup
/// failure is never mistaken for a deletion.
fn text_at(store: &MemoryStore, sha: &str, path: &str) -> Result<Option<String>, String> {
    Ok(bytes_at(store, sha, path)?.map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
}

/// [`text_at`], as the bytes the commit holds.
fn bytes_at(store: &MemoryStore, sha: &str, path: &str) -> Result<Option<Vec<u8>>, String> {
    let listing = store.git_ok(&store.paths.repo, &["ls-tree", "-z", sha, "--", path])?;
    if listing.trim_matches('\0').is_empty() {
        return Ok(None);
    }
    let output = store.git(&["show", &format!("{sha}:{path}")])?;
    if output.success {
        Ok(Some(output.stdout))
    } else {
        Err(format!("git show: {}", output.reason()))
    }
}

/// What adopting a file that is not UTF-8 does: it cannot be merged as text, so its bytes are
/// copied where there is nothing, and go beside whatever else is there.
fn decide_bytes(
    base: Option<Option<&str>>,
    merged_before: bool,
    nothing_here: bool,
    same_here: bool,
) -> Action {
    if same_here {
        return Action::Skip;
    }
    match base {
        // Merged before and deleted here since.
        None if nothing_here && merged_before => Action::Skip,
        None | Some(None) if nothing_here => Action::Copy,
        _ => Action::Conflict,
    }
}

fn adopt_commit(target: &MemoryStore, source: &str) -> Option<String> {
    let grep = format!("--grep=chore(adopt): merge {source} at ");
    let sha = target
        .git_ok(
            &target.paths.repo,
            &["log", "-1", "--format=%H", "--fixed-strings", &grep],
        )
        .ok()?;
    let sha = sha.trim();
    (!sha.is_empty()).then(|| sha.to_owned())
}

/// The ledger of `target`; a ledger file that no longer parses is kept aside as
/// `adoptions.json.unreadable` (never deleted) and an empty ledger is returned. One that cannot be
/// read or moved aside is an error, since the next write would replace it.
fn load_ledger(target: &MemoryStore) -> Result<Vec<LedgerEntry>, String> {
    let path = ledger_path(target);
    let Some(bytes) = read_if_there(&path)? else {
        return Ok(Vec::new());
    };
    match serde_json::from_slice(&bytes) {
        Ok(ledger) => Ok(ledger),
        Err(error) => {
            maho_support::rename_over(&path, &path.with_extension("json.unreadable")).map_err(
                |held| {
                    format!(
                        "{} is unreadable ({error}) and could not be moved aside: {held}",
                        path.display()
                    )
                },
            )?;
            crate::engine::warn(&format!(
                "memory: the adoption ledger of {} is unreadable ({error}); kept as {LEDGER_FILE}.unreadable",
                target.identity
            ));
            Ok(Vec::new())
        }
    }
}

/// The ref in the adopting store that holds the source commit last adopted in full (every
/// changed path merged): the base of the next adoption, kept in the adopting store so a reset or
/// recreated source and a lost ledger do not lose it.
pub fn adopted_ref(source: &str) -> String {
    let hash: String = crate::store::sha256_hex(source).chars().take(16).collect();
    format!("refs/mhc-adopted/{hash}")
}

fn incoming_ref(source: &str) -> String {
    format!("{}-incoming", adopted_ref(source))
}

fn resolve(store: &MemoryStore, reference: &str) -> Option<String> {
    store
        .git(&[
            "rev-parse",
            "--verify",
            "-q",
            &format!("{reference}^{{commit}}"),
        ])
        .ok()
        .filter(|output| output.success)
        .map(|output| output.text().trim().to_owned())
}

fn content_paths_at(store: &MemoryStore, sha: &str) -> Result<BTreeMap<String, String>, String> {
    let listing = store.git_ok(&store.paths.repo, &["ls-tree", "-r", "-z", sha])?;
    Ok(crate::git_tree::parse_ls_tree_blobs(&listing)
        .into_iter()
        .filter(|blob| crate::engine::is_content_path(&blob.path))
        .map(|blob| (blob.path, blob.oid))
        .collect())
}

/// How the base of each path of one adoption is known.
enum Base {
    /// The source commit last adopted in full, read from the adopting store's own ref.
    Adopted(String),
    /// A first adoption: nothing of this source was ever merged, so every path has no base.
    First,
    /// The source was adopted before but its base commit is gone (an adoption from a build that
    /// kept no ref, with the objects pruned): the per-path blob ids of the ledger are used when
    /// the objects still exist, and a path with no readable base is never overwritten blindly.
    Lost(BTreeMap<String, String>),
}

/// Merge the committed content of each existing store in `sources` into `target` (§2.5). Each
/// source's `HEAD` is fetched into the adopting store, and the paths that changed since the
/// source commit last adopted in full are merged three-way against that commit. A source whose
/// `HEAD` was already adopted in full is skipped. A source that cannot be read (a fetch or lookup
/// failure) is reported, merges what it can, and keeps its previous base so the rest is retried
/// on the next run. `date` (`yyyymmdd`) and `machine` name the conflict files. Returns the new
/// ledger entries. The caller has opened `target`.
pub fn adopt(
    root: &Path,
    target: &MemoryStore,
    sources: &[String],
    date: &str,
    machine: &str,
) -> Result<Vec<LedgerEntry>, String> {
    let mut ledger = load_ledger(target)?;
    let pending: Vec<(MemoryStore, String)> = sources
        .iter()
        .filter(|source| **source != target.identity)
        .map(|source| MemoryStore::new(root, source))
        .filter(|store| store.paths.repo.join(".git").is_dir())
        .filter_map(|store| store.head().map(|head| (store, head)))
        .filter(
            |(store, head)| match resolve(target, &adopted_ref(&store.identity)) {
                Some(adopted) => adopted != *head,
                None => !ledger
                    .iter()
                    .rev()
                    .find(|entry| entry.source == store.identity)
                    .is_some_and(|entry| entry.head == *head && entry.skipped.is_empty()),
            },
        )
        .collect();
    if pending.is_empty() {
        return Ok(Vec::new());
    }
    let machine = safe_form(machine);
    let _writer = target.writer_lock("memory-adopt")?;
    let mut entries = Vec::new();
    for (source, _) in pending {
        match adopt_one(target, &source, &ledger, date, &machine) {
            Ok(entry) => {
                ledger.push(entry.clone());
                write_atomic(
                    &ledger_path(target),
                    serde_json::to_string_pretty(&ledger)
                        .map_err(|error| error.to_string())?
                        .as_bytes(),
                )?;
                entries.push(entry);
            }
            Err(error) => crate::engine::warn(&format!(
                "memory: adopting {} into {} skipped, retried next time: {error}",
                source.identity, target.identity
            )),
        }
    }
    Ok(entries)
}

fn adopt_one(
    target: &MemoryStore,
    source: &MemoryStore,
    ledger: &[LedgerEntry],
    date: &str,
    machine: &str,
) -> Result<LedgerEntry, String> {
    let incoming = incoming_ref(&source.identity);
    let source_repo = source.paths.repo.to_string_lossy().into_owned();
    target.git_ok(
        &target.paths.repo,
        &[
            "fetch",
            "-q",
            "--no-tags",
            &source_repo,
            &format!("+HEAD:{incoming}"),
        ],
    )?;
    let head = resolve(target, &incoming).ok_or("the fetched source HEAD is not a commit")?;
    let incoming_blobs = content_paths_at(target, &head)?;
    let history: Vec<&LedgerEntry> = ledger
        .iter()
        .filter(|entry| entry.source == source.identity)
        .collect();
    let merged_before: std::collections::BTreeSet<&str> = history
        .iter()
        .flat_map(|entry| entry.merged.iter().map(String::as_str))
        .collect();
    let base = match resolve(target, &adopted_ref(&source.identity)) {
        Some(sha) => Base::Adopted(sha),
        None if history.is_empty() && adopt_commit(target, &source.identity).is_none() => {
            Base::First
        }
        None => Base::Lost(
            history
                .iter()
                .rev()
                .find(|entry| !entry.blobs.is_empty())
                .map(|entry| entry.blobs.clone())
                .unwrap_or_default(),
        ),
    };
    let paths: Vec<String> = match &base {
        Base::Adopted(sha) => target
            .git_ok(
                &target.paths.repo,
                &["diff", "--name-only", "-z", "--no-renames", sha, &head],
            )?
            .split('\0')
            .filter(|path| crate::engine::is_content_path(path))
            .map(str::to_owned)
            .collect(),
        Base::First | Base::Lost(_) => incoming_blobs.keys().cloned().collect(),
    };
    let committed: BTreeMap<String, Option<String>> = target
        .committed_files()?
        .into_iter()
        .map(|file| (file.path, file.content))
        .collect();
    let mut entry = LedgerEntry {
        source: source.identity.clone(),
        source_repo,
        head: head.clone(),
        adopted_at: crate::engine::now_iso(),
        blobs: incoming_blobs,
        ..LedgerEntry::default()
    };
    let mut written = Vec::new();
    for path in paths {
        let looked_up = bytes_at(target, &head, &path).and_then(|peer| {
            let path_base = match &base {
                Base::Adopted(sha) => Some(text_at(target, sha, &path)?),
                Base::First => Some(None),
                Base::Lost(blobs) => match blobs.get(&path) {
                    Some(oid) => target
                        .git(&["cat-file", "blob", oid])
                        .ok()
                        .filter(|output| output.success)
                        .map(|output| Some(output.text())),
                    None => None,
                },
            };
            let local = match committed.get(&path) {
                Some(Some(content)) => Some(content.clone()),
                Some(None) => Some(
                    target
                        .committed_text(&path)
                        .ok_or_else(|| format!("{path}: unreadable at HEAD"))?,
                ),
                None => None,
            };
            let on_disk = OnDisk::read(&target.paths.repo.join(&path))?;
            Ok((peer, path_base, local, on_disk))
        });
        let (peer, path_base, local, on_disk) = match looked_up {
            Ok(found) => found,
            Err(error) => {
                crate::engine::warn(&format!(
                    "memory: adopting {path} from {} skipped: {error}",
                    source.identity
                ));
                entry.skipped.push(path);
                continue;
            }
        };
        let unchanged = matches!(&base, Base::Lost(blobs)
            if blobs.contains_key(&path) && blobs.get(&path) == entry.blobs.get(&path));
        let peer_text = match peer.as_deref().map(std::str::from_utf8) {
            None => Ok(None),
            Some(Ok(text)) => Ok(Some(text)),
            Some(Err(_)) => Err(()),
        };
        let action = match (peer_text, path_base) {
            (Err(()), _) if unchanged => Action::Skip,
            (Err(()), path_base) => decide_bytes(
                path_base.as_ref().map(Option::as_deref),
                merged_before.contains(path.as_str()),
                local.is_none() && on_disk.is(None),
                std::fs::read(target.paths.repo.join(&path)).ok() == peer,
            ),
            (Ok(peer), Some(path_base)) => {
                decide(&path, path_base.as_deref(), local.as_deref(), on_disk, peer)
            }
            // No base can be read: never overwrite or delete on a guess.
            (Ok(peer), None) => decide_without_base(
                &path,
                merged_before.contains(path.as_str()),
                local.as_deref(),
                on_disk,
                peer,
            ),
        };
        match action {
            Action::Skip => {}
            Action::Write(text) => {
                write_atomic(&target.paths.repo.join(&path), text.as_bytes())?;
                entry.merged.push(path.clone());
                written.push(path);
            }
            Action::Copy => {
                let Some(peer) = peer else { continue };
                write_atomic(&target.paths.repo.join(&path), &peer)?;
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
                let conflict = conflict_path(&target.paths.repo, &path, date, machine, &peer);
                if !committed.contains_key(&conflict) {
                    write_atomic(&target.paths.repo.join(&conflict), &peer)?;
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
    // Only a fully merged commit becomes the next base; a skipped path is retried from the old one.
    if !entry.skipped.is_empty() {
        entry.blobs.clear();
    }
    if entry.skipped.is_empty() {
        target.git_ok(
            &target.paths.repo,
            &["update-ref", &adopted_ref(&source.identity), &head],
        )?;
    }
    target.git_ok(&target.paths.repo, &["update-ref", "-d", &incoming])?;
    if !entry.conflicts.is_empty() {
        crate::engine::warn(&format!(
            "memory: adopting {} into {} kept {} conflicting file(s) as .sync-conflict- copies",
            source.identity,
            target.identity,
            entry.conflicts.len()
        ));
    }
    Ok(entry)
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
    let date = jiff::Timestamp::now().strftime("%Y%m%d").to_string();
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
    fn a_local_note_that_is_not_utf8_is_kept_and_the_source_goes_beside_it() {
        if !crate::engine::git_available() {
            return;
        }
        let root = tempfile::tempdir().expect("root");
        let peer = "---\ndescription: a\n---\nold\n";
        store_with(
            root.path(),
            "app-1111aaaa",
            &[("notes/a.md", peer), ("notes/b.md", peer)],
        );
        let target = store_with(root.path(), "app-2222bbbb", &[]);
        let repo = &target.paths.repo;
        let utf16 = b"\xff\xfe\x00\xac\x0a\x00";
        write_atomic(&repo.join("notes/a.md"), utf16).expect("note");
        // The first name of the copy holds a file that is not text either.
        let taken = "notes/a.md.sync-conflict-20261221-m.md";
        write_atomic(&repo.join(taken), utf16).expect("copy");

        let sources = ["app-1111aaaa".to_owned()];
        let entries = adopt(root.path(), &target, &sources, "20261221", "m").expect("adopt");

        assert_eq!(std::fs::read(repo.join("notes/a.md")).expect("a"), utf16);
        assert_eq!(std::fs::read(repo.join(taken)).expect("copy"), utf16);
        let copy = "notes/a.md.sync-conflict-20261221-m-2.md";
        assert_eq!(entries[0].conflicts, [copy]);
        assert_eq!(target.committed_text(copy).as_deref(), Some(peer));
        assert_eq!(target.committed_text("notes/b.md").as_deref(), Some(peer));
    }

    #[test]
    fn a_source_note_that_is_not_utf8_is_adopted_byte_for_byte() {
        if !crate::engine::git_available() {
            return;
        }
        let root = tempfile::tempdir().expect("root");
        let source = store_with(root.path(), "app-1111aaaa", &[]);
        let cp949 = b"\xb0\xa1\xb3\xaa\n".as_slice();
        let utf16 = b"\xff\xfe\x00\xac\x0a\x00".as_slice();
        let notes = [
            ("notes/cp949.md", cp949),
            ("notes/utf16.md", utf16),
            ("notes/both.md", cp949),
        ];
        for (path, bytes) in notes {
            write_atomic(&source.paths.repo.join(path), bytes).expect("write");
        }
        let guard = source.writer_lock("test").expect("lock");
        source
            .commit_paths(&notes.map(|(path, _)| path.to_owned()), "test: content")
            .expect("commit");
        drop(guard);
        let own = "---\ndescription: b\n---\nmine\n";
        let target = store_with(root.path(), "app-2222bbbb", &[("notes/both.md", own)]);
        let sources = ["app-1111aaaa".to_owned()];

        let entries = adopt(root.path(), &target, &sources, "20261221", "m").expect("adopt");

        let copy = "notes/both.md.sync-conflict-20261221-m.md";
        assert_eq!(entries[0].conflicts, [copy]);
        let head = target.head().expect("head");
        for (path, bytes) in [
            ("notes/cp949.md", cp949),
            ("notes/utf16.md", utf16),
            ("notes/both.md", own.as_bytes()),
            (copy, cp949),
        ] {
            let on_disk = std::fs::read(target.paths.repo.join(path)).expect("read");
            assert_eq!(on_disk, bytes, "{path}");
            let committed = bytes_at(&target, &head, path).expect("git");
            assert_eq!(committed.as_deref(), Some(bytes), "{path}");
        }
        let again = adopt(root.path(), &target, &sources, "20261221", "m").expect("again");
        assert!(again.is_empty());
    }

    #[test]
    fn bytes_are_never_put_over_what_is_here() {
        // Nothing here and never merged; merged and deleted here; deleted here, changed there.
        assert!(matches!(
            decide_bytes(Some(None), false, true, false),
            Action::Copy
        ));
        assert!(matches!(
            decide_bytes(None, true, true, false),
            Action::Skip
        ));
        assert!(matches!(
            decide_bytes(Some(Some("b")), true, true, false),
            Action::Conflict
        ));
        // Something else is here, or the same bytes.
        assert!(matches!(
            decide_bytes(Some(None), false, false, false),
            Action::Conflict
        ));
        assert!(matches!(
            decide_bytes(None, false, false, true),
            Action::Skip
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_local_note_that_cannot_be_read_is_skipped_alone() {
        use std::os::unix::fs::PermissionsExt;
        if !crate::engine::git_available() {
            return;
        }
        let root = tempfile::tempdir().expect("root");
        let peer = "---\ndescription: a\n---\nold\n";
        store_with(
            root.path(),
            "app-1111aaaa",
            &[("notes/a.md", peer), ("notes/b.md", peer)],
        );
        let target = store_with(root.path(), "app-2222bbbb", &[]);
        let kept = target.paths.repo.join("notes/a.md");
        write_atomic(&kept, b"mine\n").expect("note");
        let mode = std::fs::Permissions::from_mode;
        std::fs::set_permissions(&kept, mode(0o000)).expect("chmod");
        // Permissions do not stop root.
        if std::fs::read(&kept).is_ok() {
            return;
        }

        let sources = ["app-1111aaaa".to_owned()];
        let entries = adopt(root.path(), &target, &sources, "20261221", "m").expect("adopt");

        std::fs::set_permissions(&kept, mode(0o600)).expect("chmod");
        assert_eq!(std::fs::read(&kept).expect("a"), b"mine\n");
        assert_eq!(entries[0].skipped, ["notes/a.md"]);
        assert_eq!(target.committed_text("notes/b.md").as_deref(), Some(peer));
    }

    #[test]
    fn a_ledger_that_cannot_be_moved_aside_is_not_overwritten() {
        if !crate::engine::git_available() {
            return;
        }
        let root = tempfile::tempdir().expect("root");
        let note = "---\ndescription: a\n---\nold\n";
        store_with(root.path(), "app-1111aaaa", &[("notes/a.md", note)]);
        let target = store_with(root.path(), "app-2222bbbb", &[]);
        let ledger = ledger_path(&target);
        let aside = ledger.with_extension("json.unreadable");
        let not_utf8 = b"[\"\xff\"]";
        write_atomic(&ledger, not_utf8).expect("ledger");
        // A folder in the way of the name it is kept under.
        write_atomic(&aside.join("x"), b"x").expect("folder");
        let sources = ["app-1111aaaa".to_owned()];

        let error = adopt(root.path(), &target, &sources, "20261221", "m").expect_err("held");

        assert!(error.contains("could not be moved aside"), "{error}");
        assert_eq!(std::fs::read(&ledger).expect("ledger"), not_utf8);
        assert_eq!(target.committed_text("notes/a.md"), None);

        std::fs::remove_dir_all(&aside).expect("free the name");
        let entries = adopt(root.path(), &target, &sources, "20261221", "m").expect("adopt");
        assert_eq!(std::fs::read(&aside).expect("kept"), not_utf8);
        assert_eq!(read_ledger(&target), entries);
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
    fn union_adds_only_what_the_peer_added_since_the_base() {
        let merged = union_text_from(Some("a\nb\n"), "b\n", "a\nb\nc\n");
        let lines: Vec<&str> = merged.lines().filter(|line| !line.is_empty()).collect();
        assert_eq!(lines, vec!["b", "c"]);
        assert_eq!(
            union_text_from(None, "b\n", "a\nb\nc\n"),
            union_text("b\n", "a\nb\nc\n")
        );
        assert!(matches!(
            decide(
                "notes/facts/f.md",
                Some("- a\n- b\n"),
                Some("- b\n"),
                Some("- b\n"),
                Some("- a\n- b\n- c\n"),
            ),
            Action::Write(text) if text == "- b\n\n- c\n"
        ));
        // The source did not change the file since the base: even a dirty local copy stands.
        assert!(matches!(
            decide(
                "notes/a.md",
                Some("b\n"),
                Some("b\n"),
                Some("wip\n"),
                Some("b\n")
            ),
            Action::Skip
        ));
    }

    fn recreate(root: &Path, identity: &str, files: &[(&str, &str)]) -> MemoryStore {
        std::fs::remove_dir_all(
            root.join(crate::identity_layout::AGENTS_DIRNAME)
                .join(identity),
        )
        .expect("remove source");
        store_with(root, identity, files)
    }

    #[test]
    fn a_recreated_source_or_a_lost_ledger_keeps_the_adopted_base() {
        if !crate::engine::git_available() {
            return;
        }
        let root = tempfile::tempdir().expect("root");
        let note = |body: &str| format!("---\ndescription: n\n---\n{body}\n");
        let (a, b) = (note("alpha"), note("beta"));
        let old_head = store_with(
            root.path(),
            "app-1111aaaa",
            &[("notes/a.md", &a), ("notes/b.md", &b)],
        )
        .head()
        .expect("head");
        let target = MemoryStore::new(root.path(), "app-2222bbbb");
        target.open().expect("open");
        let sources = vec!["app-1111aaaa".to_owned()];
        adopt(root.path(), &target, &sources, "20261221", "m").expect("first");
        commit_changes(
            &target,
            &[
                ("notes/a.md", None),
                ("notes/b.md", Some(&note("beta edited here"))),
            ],
        );

        // The source store is recreated: its new history does not contain the ledger's HEAD (an
        // extra file keeps the recreated commit from hashing to the old one).
        let source = recreate(
            root.path(),
            "app-1111aaaa",
            &[
                ("notes/a.md", &a),
                ("notes/b.md", &b),
                ("notes/recreated.md", &note("recreated")),
            ],
        );
        commit_changes(&source, &[("notes/c.md", Some(&note("gamma")))]);
        assert!(
            !source
                .git(&["cat-file", "-e", &format!("{old_head}^{{commit}}")])
                .expect("git")
                .success
        );
        let entries = adopt(root.path(), &target, &sources, "20261221", "m").expect("again");
        assert_eq!(entries.len(), 1);
        assert_eq!(target.committed_text("notes/a.md"), None);
        assert_eq!(
            target.committed_text("notes/b.md"),
            Some(note("beta edited here"))
        );
        assert_eq!(target.committed_text("notes/c.md"), Some(note("gamma")));
        assert_eq!(
            target.committed_text("notes/recreated.md"),
            Some(note("recreated"))
        );
        assert!(conflict_files(&target).is_empty());

        // The ledger becomes unreadable: it is kept aside and the adoption commit is the base.
        std::fs::write(ledger_path(&target), "{ not json").expect("corrupt");
        commit_changes(&source, &[("notes/d.md", Some(&note("delta")))]);
        let entries = adopt(root.path(), &target, &sources, "20261221", "m").expect("third");
        assert_eq!(entries.len(), 1);
        assert_eq!(target.committed_text("notes/a.md"), None);
        assert_eq!(
            target.committed_text("notes/b.md"),
            Some(note("beta edited here"))
        );
        assert_eq!(target.committed_text("notes/d.md"), Some(note("delta")));
        assert!(conflict_files(&target).is_empty());
        assert!(
            ledger_path(&target)
                .with_extension("json.unreadable")
                .is_file()
        );
        assert_eq!(read_ledger(&target), entries);
    }

    #[test]
    fn without_any_base_a_removed_merged_file_stays_removed() {
        if !crate::engine::git_available() {
            return;
        }
        let root = tempfile::tempdir().expect("root");
        let note = "---\ndescription: n\n---\nalpha\n";
        store_with(root.path(), "app-1111aaaa", &[("notes/a.md", note)]);
        let target = MemoryStore::new(root.path(), "app-2222bbbb");
        target.open().expect("open");
        // A ledger that remembers bringing notes/a.md in, with no adoption commit to use as base.
        let ledger = vec![LedgerEntry {
            source: "app-1111aaaa".to_owned(),
            head: "0".repeat(40),
            merged: vec!["notes/a.md".to_owned()],
            ..LedgerEntry::default()
        }];
        write_atomic(
            &ledger_path(&target),
            serde_json::to_string(&ledger).expect("json").as_bytes(),
        )
        .expect("ledger");
        assert_eq!(adopt_commit(&target, "app-1111aaaa"), None);
        adopt(
            root.path(),
            &target,
            &["app-1111aaaa".to_owned()],
            "20261221",
            "m",
        )
        .expect("adopt");
        assert_eq!(target.committed_text("notes/a.md"), None);
        assert!(conflict_files(&target).is_empty());
    }

    fn loose_object(store: &MemoryStore, rev: &str) -> PathBuf {
        let oid = store
            .git_ok(&store.paths.repo, &["rev-parse", rev])
            .expect("oid");
        let oid = oid.trim();
        store
            .paths
            .repo
            .join(".git/objects")
            .join(&oid[..2])
            .join(&oid[2..])
    }

    #[test]
    fn a_failed_lookup_is_not_read_as_a_deletion() {
        if !crate::engine::git_available() {
            return;
        }
        let root = tempfile::tempdir().expect("root");
        let note = |body: &str| format!("---\ndescription: n\n---\n{body}\n");
        let source = store_with(root.path(), "app-1111aaaa", &[("notes/x.md", &note("one"))]);
        let target = MemoryStore::new(root.path(), "app-2222bbbb");
        target.open().expect("open");
        let sources = vec!["app-1111aaaa".to_owned()];
        adopt(root.path(), &target, &sources, "20261221", "m").expect("first");
        commit_changes(&source, &[("notes/x.md", Some(&note("two")))]);
        // The new blob goes missing: git still lists the path but cannot read it.
        let blob = loose_object(&source, "HEAD:notes/x.md");
        let bytes = std::fs::read(&blob).expect("blob");
        std::fs::remove_file(&blob).expect("remove blob");
        assert!(text_at(&source, "HEAD", "notes/x.md").is_err());
        assert_eq!(text_at(&source, "HEAD", "notes/none.md"), Ok(None));
        let entries = adopt(root.path(), &target, &sources, "20261221", "m").expect("again");
        assert!(entries.is_empty());
        assert_eq!(target.committed_text("notes/x.md"), Some(note("one")));
        assert!(conflict_files(&target).is_empty());
        // Once the source is readable again, the change it could not deliver arrives.
        std::fs::write(&blob, bytes).expect("restore blob");
        let entries = adopt(root.path(), &target, &sources, "20261221", "m").expect("third");
        assert_eq!(entries.len(), 1);
        assert_eq!(target.committed_text("notes/x.md"), Some(note("two")));
        assert!(conflict_files(&target).is_empty());
    }

    #[test]
    fn a_path_skipped_on_lookup_is_retried_from_the_same_base() {
        if !crate::engine::git_available() {
            return;
        }
        let root = tempfile::tempdir().expect("root");
        let fact = |body: &str| format!("---\ndescription: f\n---\n{body}\n");
        let source = store_with(
            root.path(),
            "app-1111aaaa",
            &[("notes/facts/x.md", &fact("- one"))],
        );
        let target = MemoryStore::new(root.path(), "app-2222bbbb");
        target.open().expect("open");
        let sources = vec!["app-1111aaaa".to_owned()];
        adopt(root.path(), &target, &sources, "20261221", "m").expect("first");
        let base = resolve(&target, &adopted_ref("app-1111aaaa")).expect("adopted ref");
        commit_changes(
            &target,
            &[("notes/facts/x.md", Some(&fact("- one\n- local")))],
        );
        commit_changes(
            &source,
            &[
                ("notes/facts/x.md", Some(&fact("- one\n- two"))),
                ("notes/y.md", Some(&fact("why"))),
            ],
        );
        // The base version of x.md is no longer readable in the adopting store.
        let blob = loose_object(&target, &format!("{base}:notes/facts/x.md"));
        let bytes = std::fs::read(&blob).expect("blob");
        std::fs::remove_file(&blob).expect("remove blob");
        let entries = adopt(root.path(), &target, &sources, "20261221", "m").expect("again");
        assert_eq!(entries[0].skipped, vec!["notes/facts/x.md".to_owned()]);
        assert!(entries[0].blobs.is_empty());
        assert_eq!(target.committed_text("notes/y.md"), Some(fact("why")));
        assert_eq!(
            resolve(&target, &adopted_ref("app-1111aaaa")).as_deref(),
            Some(base.as_str())
        );
        // The source has no new commit, but the skipped path is retried from the old base.
        std::fs::write(&blob, bytes).expect("restore blob");
        let entries = adopt(root.path(), &target, &sources, "20261221", "m").expect("retry");
        assert_eq!(entries.len(), 1);
        assert!(entries[0].skipped.is_empty());
        let text = target.committed_text("notes/facts/x.md").expect("x");
        assert!(text.contains("- local") && text.contains("- two"), "{text}");
        assert_eq!(target.committed_text("notes/y.md"), Some(fact("why")));
        assert!(conflict_files(&target).is_empty());
        assert_ne!(
            resolve(&target, &adopted_ref("app-1111aaaa")).as_deref(),
            Some(base.as_str())
        );
    }

    #[test]
    fn a_union_of_two_sources_keeps_local_lines_after_a_source_is_recreated() {
        if !crate::engine::git_available() {
            return;
        }
        let root = tempfile::tempdir().expect("root");
        let fact = |body: &str| format!("---\ndescription: f\n---\n{body}\n");
        store_with(
            root.path(),
            "one-1111aaaa",
            &[("notes/facts/f.md", &fact("- from one"))],
        );
        store_with(
            root.path(),
            "two-2222bbbb",
            &[("notes/facts/f.md", &fact("- from two"))],
        );
        let target = MemoryStore::new(root.path(), "app-3333cccc");
        target.open().expect("open");
        let sources = vec!["one-1111aaaa".to_owned(), "two-2222bbbb".to_owned()];
        adopt(root.path(), &target, &sources, "20261221", "m").expect("first");
        let merged = target.committed_text("notes/facts/f.md").expect("f");
        assert!(
            merged.contains("- from one") && merged.contains("- from two"),
            "{merged}"
        );
        commit_changes(
            &target,
            &[("notes/facts/f.md", Some(&format!("{merged}- mine\n")))],
        );
        recreate(
            root.path(),
            "one-1111aaaa",
            &[
                ("notes/facts/f.md", &fact("- from one\n- one again")),
                ("notes/recreated.md", &fact("new history")),
            ],
        );
        let entries = adopt(root.path(), &target, &sources, "20261221", "m").expect("again");
        assert_eq!(entries.len(), 1);
        let text = target.committed_text("notes/facts/f.md").expect("f");
        for line in ["- from one", "- from two", "- mine", "- one again"] {
            assert!(text.contains(line), "{line} missing: {text}");
        }
        assert!(conflict_files(&target).is_empty());

        // Without the adopted ref (an adoption recorded by an older build), the ledger's blob ids
        // are the base, and a missing base never becomes a blind overwrite.
        target
            .git_ok(
                &target.paths.repo,
                &["update-ref", "-d", &adopted_ref("one-1111aaaa")],
            )
            .expect("drop ref");
        recreate(
            root.path(),
            "one-1111aaaa",
            &[
                (
                    "notes/facts/f.md",
                    &fact("- from one\n- one again\n- third"),
                ),
                ("notes/recreated.md", &fact("history three")),
            ],
        );
        adopt(root.path(), &target, &sources, "20261221", "m").expect("third");
        let text = target.committed_text("notes/facts/f.md").expect("f");
        for line in [
            "- from one",
            "- from two",
            "- mine",
            "- one again",
            "- third",
        ] {
            assert!(text.contains(line), "{line} missing: {text}");
        }
        assert_eq!(
            target.committed_text("notes/recreated.md"),
            Some(fact("history three"))
        );
        assert!(conflict_files(&target).is_empty());
    }

    #[test]
    fn without_a_base_nothing_is_deleted_or_overwritten_blindly() {
        // A source deletion with no base is not applied.
        assert!(matches!(
            decide_without_base("notes/a.md", true, Some("l\n"), Some("l\n"), None),
            Action::Skip
        ));
        // A file removed here after an earlier adoption stays removed.
        assert!(matches!(
            decide_without_base("notes/a.md", true, None, None, Some("p\n")),
            Action::Skip
        ));
        // A file this store never had arrives.
        assert!(matches!(
            decide_without_base("notes/a.md", false, None, None, Some("p\n")),
            Action::Write(text) if text == "p\n"
        ));
        // A differing ordinary file becomes a conflict copy, never an overwrite.
        assert!(matches!(
            decide_without_base("notes/a.md", false, Some("l\n"), Some("l\n"), Some("p\n")),
            Action::Conflict
        ));
        // A differing union file only gains lines.
        assert!(matches!(
            decide_without_base(
                "notes/facts/a.md",
                false,
                Some("- l\n"),
                Some("- l\n"),
                Some("- p\n"),
            ),
            Action::Write(text) if text == "- l\n\n- p\n"
        ));
        // A dirty working file is left alone.
        assert!(matches!(
            decide_without_base("notes/a.md", false, Some("l\n"), Some("wip\n"), Some("p\n")),
            Action::Conflict
        ));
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
