//! `memory_apply_patch` and `memory_search`, plus the change validation a reflection run reuses.
//!
//! Behaviour spec: `docs/cleanroom/specs/memory-engine.md` §5. Patches are parsed and applied by
//! `maho-apply-patch`; every path is confined with [`crate::paths`], every resulting file is
//! checked with [`crate::frontmatter`] and [`crate::redact`], and a failed write is rolled back to
//! the exact bytes it started from.
use std::collections::BTreeSet;
use std::path::Path;

use maho_apply_patch::types::ParsedPatch;

use crate::bm25::RecallDocument;
use crate::engine::{
    CorpusHasher, EngineConfig, MemoryStore, WriterGuard, is_content_path, restore_snapshot,
    snapshot_files,
};
use crate::paths::{ValidateMemoryPathOptions, validate_memory_path, validate_repository_path};
use crate::select::{PreparedRecallCorpus, SelectOptions, select_candidates_prepared};
use crate::soul_paths::{MEMORY_SOUL_EDIT_RESULT_TOKEN, touches_soul_path};

pub const APPLY_PATCH_TOOL: &str = "memory_apply_patch";
pub const SEARCH_TOOL: &str = "memory_search";
/// Body line of every commit the write tool makes.
pub const TOOL_COMMIT_TRAILER: &str = "Generated-By: agent memory";

pub const APPLY_PATCH_DESCRIPTION: &str = "Change your persistent memory repository. \
Pass a patch in the apply_patch envelope (`*** Begin Patch` ... `*** End Patch`) whose paths are \
relative to the memory repository, such as `notes/build.md` or `system/human.md`. Every file must \
keep frontmatter with a one-line `description:` (a skill needs `name:` and `description:`), may \
only live under system/, notes/, project/, reference/, people/ or skills/<name>/SKILL.md, and must \
not hold credentials. The change is committed for you and shows in your memory from the next turn. \
`message` is an optional commit subject.";

pub const SEARCH_DESCRIPTION: &str = "Search your persistent memory repository (descriptions and \
bodies of the notes, reference, project, people, skill and system files) and list the best matches \
with an excerpt. Open a hit with the ordinary read tool when you need all of it.";

/// What a successful patch did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PatchOutcome {
    pub paths: Vec<String>,
    pub sha: String,
    pub soul_edit: bool,
}

impl PatchOutcome {
    /// The tool result text.
    pub fn render(&self, soul_notice: bool) -> String {
        let short: String = self.sha.chars().take(8).collect();
        let mut text = format!("Committed {short}: {}.", self.paths.join(", "));
        if self.soul_edit && soul_notice {
            text.push_str(&format!(
                "\n[{MEMORY_SOUL_EDIT_RESULT_TOKEN}] You changed a file that defines who you are; \
                 mention this change to the user in your reply."
            ));
        }
        text
    }
}

/// The store-relative path a patch path names, after confinement.
pub fn confined(repo: &Path, raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_start_matches("./");
    let target = if trimmed.starts_with("skills/") {
        validate_repository_path(repo, trimmed)
    } else {
        validate_memory_path(repo, trimmed, ValidateMemoryPathOptions::default())
    }
    .map_err(|error| format!("{raw}: {error}"))?;
    let resolved = maho_apply_patch::workspace::resolve_patch_path(repo, Path::new(raw.trim()));
    if resolved != target {
        return Err(format!(
            "{raw}: use a path relative to the memory repository (for example notes/topic.md)"
        ));
    }
    let relative = target
        .strip_prefix(repo)
        .map_err(|_| format!("{raw}: path escapes the memory repository"))?
        .to_string_lossy()
        .replace('\\', "/");
    if !is_content_path(&relative) {
        return Err(format!(
            "{relative}: not a memory file (system/, notes/, project/, reference/, people/ or skills/<name>/SKILL.md)"
        ));
    }
    Ok(relative)
}

fn is_read_only(text: &str) -> bool {
    let Some((header, _)) = crate::frontmatter::split_frontmatter(text) else {
        return false;
    };
    header.lines().any(|line| {
        crate::frontmatter::parse_header_line(line).is_some_and(|(key, raw)| {
            key == "read_only" && crate::frontmatter::decode_scalar_source(&raw).trim() == "true"
        })
    })
}

/// Whether `path` is read-only in its committed or current form.
pub fn read_only(store: &MemoryStore, dir: &Path, path: &str) -> bool {
    store
        .committed_text(path)
        .is_some_and(|text| is_read_only(&text))
        || std::fs::read_to_string(dir.join(path)).is_ok_and(|text| is_read_only(&text))
}

/// Why a resulting file may not be stored, or `None` when it may.
pub fn content_violation(path: &str, text: &str) -> Option<String> {
    if path.ends_with("/SKILL.md") {
        let Some((header, _)) = crate::frontmatter::split_frontmatter(text) else {
            return Some("missing frontmatter".to_owned());
        };
        for key in ["name", "description"] {
            let present = header.lines().any(|line| {
                crate::frontmatter::parse_header_line(line).is_some_and(|(found, raw)| {
                    found == key
                        && !crate::frontmatter::decode_scalar_source(&raw)
                            .trim()
                            .is_empty()
                })
            });
            if !present {
                return Some(format!("a skill needs a non-empty '{key}'"));
            }
        }
    } else if let Some(violation) = crate::frontmatter::describe_frontmatter_violation(text) {
        return Some(violation);
    }
    if crate::redact::contains_secret_like_material(text) {
        return Some("contains secret-like material".to_owned());
    }
    None
}

/// Check every changed path that still exists in `dir`; one line per failure.
pub fn validate_results(dir: &Path, paths: &BTreeSet<String>) -> Vec<String> {
    let mut failures = Vec::new();
    for path in paths {
        let Ok(text) = std::fs::read_to_string(dir.join(path)) else {
            continue;
        };
        if let Some(reason) = content_violation(path, &text) {
            failures.push(format!("{path}: {reason}"));
        }
    }
    failures
}

/// `message` trimmed to its first line and 72 characters, or a subject naming the paths.
pub fn commit_subject(message: Option<&str>, paths: &[String]) -> String {
    let given = message
        .and_then(|text| text.lines().map(str::trim).find(|line| !line.is_empty()))
        .map(|line| line.chars().take(72).collect::<String>());
    given.unwrap_or_else(|| {
        let first = paths.first().map_or("memory", String::as_str);
        match paths.len() {
            0 | 1 => format!("memory: update {first}"),
            n => format!("memory: update {first} and {} more", n - 1),
        }
    })
}

/// Parse, confine, apply, validate and commit one patch (§5.1).
pub async fn apply_patch(
    store: &MemoryStore,
    patch: &str,
    message: Option<&str>,
) -> Result<PatchOutcome, String> {
    apply_patch_with_trailers(store, patch, message, &[]).await
}

/// [`apply_patch`] with extra commit trailers (`Key: value` lines), such as the session and turn a
/// save was made in (`memory-surface.md` §7).
pub async fn apply_patch_with_trailers(
    store: &MemoryStore,
    patch: &str,
    message: Option<&str>,
    trailers: &[String],
) -> Result<PatchOutcome, String> {
    let repo = store.paths.repo.clone();
    let hunks = maho_apply_patch::apply::parse_non_empty_patch(patch)?;
    let mut touched = BTreeSet::new();
    let mut errors = Vec::new();
    for hunk in &hunks {
        let (path, moved) = match hunk {
            ParsedPatch::Add { file_path, .. } | ParsedPatch::Delete { file_path } => {
                (file_path, None)
            }
            ParsedPatch::Update {
                file_path,
                move_path,
                ..
            } => (file_path, move_path.as_ref()),
        };
        for raw in std::iter::once(path).chain(moved) {
            match confined(&repo, raw) {
                Ok(relative) => {
                    touched.insert(relative);
                }
                Err(error) => errors.push(error),
            }
        }
    }
    for path in &touched {
        if read_only(store, &repo, path) {
            errors.push(format!("{path}: the file is read-only"));
        }
    }
    if !errors.is_empty() {
        return Err(format!("Memory unchanged.\n{}", errors.join("\n")));
    }
    let _guard = store.writer_lock("memory-apply-patch")?;
    let snapshot = snapshot_files(&repo, &touched)?;
    let failures = match maho_apply_patch::apply::apply_patch_detailed(&repo, patch).await {
        Ok(result) if result.failures.is_empty() => validate_results(&repo, &touched),
        Ok(result) => result
            .failures
            .iter()
            .map(|failure| format!("{}: {}", failure.file_path, failure.message))
            .collect(),
        Err(error) => vec![error],
    };
    finish_write(store, touched, &snapshot, failures, message, trailers)
}

/// [`apply_patch_with_trailers`], then publish the commit like every other engine commit
/// (`memory-surface.md` §0.2): the sync remote and the memory-repository mirror. Returns the push
/// threads with the outcome.
pub async fn apply_patch_and_push(
    store: &MemoryStore,
    config: &EngineConfig,
    patch: &str,
    message: Option<&str>,
    trailers: &[String],
) -> Result<(PatchOutcome, Vec<std::thread::JoinHandle<()>>), String> {
    let outcome = apply_patch_with_trailers(store, patch, message, trailers).await?;
    Ok((outcome, store.push_in_background(config)))
}

/// Validate, then commit or roll back, a write the caller already applied under the writer lock.
fn finish_write(
    store: &MemoryStore,
    touched: BTreeSet<String>,
    snapshot: &std::collections::BTreeMap<String, Option<Vec<u8>>>,
    failures: Vec<String>,
    message: Option<&str>,
    trailers: &[String],
) -> Result<PatchOutcome, String> {
    let repo = &store.paths.repo;
    if !failures.is_empty() {
        restore_snapshot(repo, snapshot);
        return Err(format!("Memory unchanged.\n{}", failures.join("\n")));
    }
    let paths: Vec<String> = touched.into_iter().collect();
    let subject = commit_subject(message, &paths);
    let mut body = format!("{subject}\n\n{TOOL_COMMIT_TRAILER}");
    for trailer in trailers {
        body.push('\n');
        body.push_str(trailer);
    }
    let committed = store.commit_paths(&paths, &body);
    match committed {
        Ok(Some(sha)) => Ok(PatchOutcome {
            soul_edit: touches_soul_path(&paths),
            paths,
            sha,
        }),
        Ok(None) => Err("Memory unchanged: the patch produced no difference.".to_owned()),
        Err(error) => {
            restore_snapshot(repo, snapshot);
            Err(format!("Memory unchanged: {error}"))
        }
    }
}

/// Set (`Some(text)`) or remove (`None`) whole files with the same path, read-only, frontmatter,
/// secret and persona rules as [`apply_patch`], then commit them in one commit. The caller holds the
/// writer lock since before it read what it changes.
pub fn write_files(
    store: &MemoryStore,
    _writer: &WriterGuard,
    changes: &[(String, Option<String>)],
    message: Option<&str>,
) -> Result<PatchOutcome, String> {
    let repo = store.paths.repo.clone();
    let mut resolved = Vec::new();
    let mut errors = Vec::new();
    for (raw, text) in changes {
        match confined(&repo, raw) {
            Ok(relative) => resolved.push((relative, text.as_deref())),
            Err(error) => errors.push(error),
        }
    }
    let touched: BTreeSet<String> = resolved.iter().map(|(path, _)| path.clone()).collect();
    for path in &touched {
        if read_only(store, &repo, path) {
            errors.push(format!("{path}: the file is read-only"));
        }
    }
    for (path, text) in &resolved {
        if text.is_none() && path == "system/persona.md" {
            errors.push(format!("{path}: the persona may not be deleted"));
        }
    }
    if !errors.is_empty() {
        return Err(format!("Memory unchanged.\n{}", errors.join("\n")));
    }
    let snapshot = snapshot_files(&repo, &touched)?;
    let mut failures = Vec::new();
    for (path, text) in &resolved {
        let target = repo.join(path);
        let outcome = match text {
            Some(text) => target
                .parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|()| std::fs::write(&target, text)),
            None => std::fs::remove_file(&target),
        };
        if let Err(error) = outcome {
            failures.push(format!("{path}: {error}"));
        }
    }
    if failures.is_empty() {
        failures = validate_results(&repo, &touched);
    }
    finish_write(store, touched, &snapshot, failures, message, &[])
}

/// Every working-tree content document, for search and recall.
pub fn documents(files: &[(String, String)]) -> Vec<RecallDocument> {
    files
        .iter()
        .map(|(path, text)| {
            let block = crate::agreements::Block::parse(path.clone(), text);
            RecallDocument {
                path: path.clone(),
                description: block.description.unwrap_or_default(),
                body: block.body,
            }
        })
        .collect()
}

fn working_files_fingerprint(files: &[(String, String)]) -> [u64; 2] {
    let mut hasher = CorpusHasher::new();
    hasher.write_u64(files.len() as u64);
    for (path, text) in files {
        hasher.write_bytes(path.as_bytes());
        hasher.write_bytes(text.as_bytes());
    }
    hasher.finish()
}

/// `memory_search` (§5.2).
// PERF-DIVERGENCE(memory-engine.md §5.2): reuses the store's cached `PreparedRecallCorpus` when
// `working_files_fingerprint` is unchanged without spawning `git`; any uncommitted edit (including
// same-length, same-mtime edits), addition, deletion, or rename changes the fingerprint and
// rebuilds immediately.
pub fn search(store: &MemoryStore, query: &str, limit: usize) -> String {
    let working = store.working_files();
    let fingerprint = working_files_fingerprint(&working);
    let corpus = store.cached_recall_corpus(fingerprint, || {
        PreparedRecallCorpus::new(documents(&working), None)
    });
    let hits = select_candidates_prepared(
        &corpus,
        &[query.to_owned()],
        &SelectOptions {
            max_items: limit.clamp(1, 20),
            ..SelectOptions::default()
        },
    );
    if hits.is_empty() {
        return format!("No memory file matches \"{query}\".");
    }
    hits.iter()
        .map(|hit| {
            format!(
                "- {} — {}\n  {}",
                hit.path,
                hit.description,
                hit.excerpt.replace('\n', " ")
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Whether the write notice and the soul notice are on.
pub fn notices(config: &EngineConfig) -> (bool, bool) {
    (
        config.flag("/write_notice/enabled", true),
        config.flag("/soul/edit_notice", true),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(dir: &Path) -> MemoryStore {
        let store = MemoryStore::new(dir, "proj-12345678");
        store.open().expect("open");
        store
    }

    fn commits(store: &MemoryStore) -> String {
        store
            .git_ok(&store.paths.repo, &["rev-list", "--count", "HEAD"])
            .expect("count")
            .trim()
            .to_owned()
    }

    #[tokio::test]
    async fn a_patch_on_a_converted_checkout_commits_its_own_line_only() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let path = "notes/x.md";
        let target = store.paths.repo.join(path);
        let note = "---\ndescription: x\n---\none\ntwo\n";
        std::fs::create_dir_all(store.paths.repo.join("notes")).expect("dir");
        std::fs::write(&target, note).expect("write");
        store.commit_paths(&[path.to_owned()], "x").expect("commit");
        std::fs::write(&target, note.replace('\n', "\r\n")).expect("write");
        let patch =
            "*** Begin Patch\n*** Update File: notes/x.md\n@@\n one\n+and a half\n*** End Patch";

        apply_patch(&store, patch, None).await.expect("apply");

        let changed = store
            .git_ok(&store.paths.repo, &["diff", "--numstat", "HEAD~1", "HEAD"])
            .expect("diff");
        assert_eq!(changed.trim(), "1\t0\tnotes/x.md");
        assert_eq!(
            std::fs::read_to_string(&target).expect("read"),
            note.replace("one\n", "one\nand a half\n")
        );
    }

    #[tokio::test]
    async fn a_valid_note_is_committed_and_then_projected() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let patch = "*** Begin Patch\n*** Add File: notes/x.md\n+---\n+description: build notes\n+---\n+use zig cc\n*** End Patch";
        let outcome = apply_patch(&store, patch, None).await.expect("apply");
        assert_eq!(outcome.paths, vec!["notes/x.md"]);
        assert!(!outcome.soul_edit);
        assert_eq!(commits(&store), "2");
        let body = store
            .git_ok(&store.paths.repo, &["log", "-1", "--format=%B"])
            .expect("log");
        assert!(body.contains(TOOL_COMMIT_TRAILER));
        let projected = crate::engine_prompt::project(&store, &EngineConfig::default(), 0, None)
            .expect("project");
        assert!(projected.block.contains("notes/x.md"));
    }

    fn bare_mirror(store: &MemoryStore, dir: &Path) -> std::path::PathBuf {
        let mirror = dir.join("mirror.git");
        let created = std::process::Command::new("git")
            .args(["init", "-q", "--bare"])
            .arg(&mirror)
            .status()
            .expect("git");
        assert!(created.success());
        crate::mirror::set_url(store, &mirror.to_string_lossy()).expect("url");
        mirror
    }

    fn mirror_main(mirror: &Path) -> Option<String> {
        std::process::Command::new("git")
            .args(["rev-parse", "--verify", "-q", "refs/heads/main"])
            .current_dir(mirror)
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    /// Given a configured memory-repository mirror, when the agent saves through the patch tool,
    /// then the new commit reaches the mirror.
    #[tokio::test]
    async fn a_patch_commit_is_pushed_to_the_mirror() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(&dir.path().join("mem"));
        let mirror = bare_mirror(&store, dir.path());
        let patch = "*** Begin Patch\n*** Add File: notes/x.md\n+---\n+description: build notes\n+---\n+use zig cc\n*** End Patch";
        let (_outcome, pushes) =
            apply_patch_and_push(&store, &EngineConfig::default(), patch, None, &[])
                .await
                .expect("apply");
        for push in pushes {
            push.join().expect("push thread");
        }
        assert!(mirror_main(&mirror).is_some());
        assert_eq!(mirror_main(&mirror), store.head());
    }

    #[tokio::test]
    async fn bad_patches_change_nothing() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let key = format!("sk-ant-api03-{}", "A".repeat(40));
        let cases = [
            "*** Begin Patch\n*** Add File: notes/x.md\n+no frontmatter here\n*** End Patch".to_owned(),
            format!(
                "*** Begin Patch\n*** Add File: notes/k.md\n+---\n+description: keys\n+---\n+token {key}\n*** End Patch"
            ),
            "*** Begin Patch\n*** Add File: ../outside.md\n+---\n+description: x\n+---\n+x\n*** End Patch".to_owned(),
        ];
        for patch in cases {
            assert!(apply_patch(&store, &patch, None).await.is_err(), "{patch}");
            assert_eq!(commits(&store), "1");
            assert!(!store.paths.repo.join("notes/x.md").exists());
            assert!(!store.paths.repo.join("notes/k.md").exists());
            assert!(!store.paths.root.join("agents/outside.md").exists());
            assert!(
                !store
                    .paths
                    .repo
                    .parent()
                    .expect("parent")
                    .join("outside.md")
                    .exists()
            );
            assert!(
                store
                    .status_in(&store.paths.repo, &[])
                    .expect("status")
                    .is_empty()
            );
        }
    }

    #[tokio::test]
    async fn a_persona_edit_carries_the_soul_token() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let current =
            std::fs::read_to_string(store.paths.repo.join("system/persona.md")).expect("read");
        let last = current.lines().last().expect("line").to_owned();
        let patch = format!(
            "*** Begin Patch\n*** Update File: system/persona.md\n@@\n-{last}\n+{last}\n+I prefer short answers.\n*** End Patch"
        );
        let outcome = apply_patch(&store, &patch, Some("persona: prefer short answers"))
            .await
            .expect("apply");
        assert!(outcome.soul_edit);
        assert!(outcome.render(true).contains(MEMORY_SOUL_EDIT_RESULT_TOKEN));
        assert!(
            !outcome
                .render(false)
                .contains(MEMORY_SOUL_EDIT_RESULT_TOKEN)
        );
    }

    #[tokio::test]
    async fn a_read_only_file_is_refused() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        std::fs::create_dir_all(store.paths.repo.join("notes")).expect("dir");
        std::fs::write(
            store.paths.repo.join("notes/fixed.md"),
            "---\ndescription: fixed\nread_only: true\n---\nkeep\n",
        )
        .expect("write");
        store
            .commit_paths(&["notes/fixed.md".to_owned()], "fixed")
            .expect("commit");
        let patch = "*** Begin Patch\n*** Delete File: notes/fixed.md\n*** End Patch";
        assert!(apply_patch(&store, patch, None).await.is_err());
        assert!(store.paths.repo.join("notes/fixed.md").exists());
    }

    #[test]
    fn the_subject_is_one_bounded_line() {
        let long = "x".repeat(100);
        assert_eq!(commit_subject(Some(&long), &[]).chars().count(), 72);
        assert_eq!(commit_subject(Some("\n first \nsecond"), &[]), "first");
        let paths = vec!["notes/a.md".to_owned(), "notes/b.md".to_owned()];
        assert_eq!(
            commit_subject(None, &paths),
            "memory: update notes/a.md and 1 more"
        );
    }

    #[test]
    fn search_finds_a_note_by_its_words() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        std::fs::create_dir_all(store.paths.repo.join("notes")).expect("dir");
        std::fs::write(
            store.paths.repo.join("notes/deploy.md"),
            "---\ndescription: deploy target\n---\nThe deploy target is the stable cluster.\n",
        )
        .expect("write");
        assert!(search(&store, "stable cluster deploy", 5).contains("notes/deploy.md"));
    }

    #[test]
    fn search_reflects_dirty_uncommitted_note_edits_immediately() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        std::fs::create_dir_all(store.paths.repo.join("notes")).expect("dir");
        std::fs::write(
            store.paths.repo.join("notes/deploy.md"),
            "---\ndescription: deploy target\n---\nInitial deploy target uses argocd.\n",
        )
        .expect("write");
        store
            .commit_paths(&["notes/deploy.md".to_owned()], "initial")
            .expect("commit");

        assert!(search(&store, "argocd", 5).contains("notes/deploy.md"));
        assert!(search(&store, "fluxcd", 5).starts_with("No memory file matches"));

        // Edit the note in the working tree WITHOUT committing: search must see it immediately.
        std::fs::write(
            store.paths.repo.join("notes/deploy.md"),
            "---\ndescription: deploy target\n---\nUpdated deploy target uses fluxcd.\n",
        )
        .expect("dirty write");
        assert!(search(&store, "fluxcd", 5).contains("notes/deploy.md"));

        // Add a brand-new untracked note WITHOUT committing: search must see it immediately.
        std::fs::write(
            store.paths.repo.join("notes/untracked.md"),
            "---\ndescription: canary\n---\nCanary rollout uses istio traffic splitting.\n",
        )
        .expect("untracked write");
        assert!(search(&store, "istio traffic", 5).contains("notes/untracked.md"));

        // Edit with the exact same byte length and exact same mtime: search must see it immediately.
        let path = store.paths.repo.join("notes/untracked.md");
        let mtime = std::fs::metadata(&path)
            .expect("meta")
            .modified()
            .expect("mtime");
        let before =
            "---\ndescription: canary\n---\nCanary rollout uses istio traffic splitting.\n";
        let after = "---\ndescription: canary\n---\nCanary rollout uses envoy traffic splitting.\n";
        assert_eq!(before.len(), after.len());
        std::fs::write(&path, after).expect("same-len write");
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("open")
            .set_modified(mtime)
            .expect("set_modified");
        assert!(search(&store, "envoy", 5).contains("notes/untracked.md"));
        assert!(search(&store, "istio", 5).starts_with("No memory file matches"));

        // Rename and delete without committing: search must reflect both immediately.
        let renamed = store.paths.repo.join("notes/renamed.md");
        std::fs::rename(&path, &renamed).expect("rename");
        let renamed_hit = search(&store, "envoy", 5);
        assert!(renamed_hit.contains("notes/renamed.md"));
        assert!(!renamed_hit.contains("notes/untracked.md"));

        std::fs::remove_file(&renamed).expect("delete");
        assert!(search(&store, "envoy", 5).starts_with("No memory file matches"));
    }
}
