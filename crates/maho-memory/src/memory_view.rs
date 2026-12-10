//! The committed view of memory that bare `/memory` and `/memory view` print, and
//! `/memory unlock`, which removes a stale git lock file from the memory repository.
//!
//! Behaviour spec: `docs/cleanroom/specs/memory-surface.md` §5.
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::agreements::Block;
use crate::engine::{CommittedFile, MemoryStore};
use crate::prompt::SLOT_ORDER;

/// The argument grammar, quoted when `/memory unlock` has no usable argument.
pub const UNLOCK_USAGE: &str = "Usage: /memory unlock <path>";

fn slot_rank(path: &str) -> (usize, String) {
    let slot = path
        .trim_start_matches("system/")
        .split('/')
        .next()
        .map_or("", |part| part.strip_suffix(".md").unwrap_or(part))
        .to_owned();
    let rank = SLOT_ORDER
        .iter()
        .position(|known| *known == slot)
        .unwrap_or(SLOT_ORDER.len());
    (rank, path.to_owned())
}

fn system_entry(file: &CommittedFile) -> String {
    let Some(content) = &file.content else {
        return format!(
            "\n{} — too large to show ({} bytes)\n",
            file.path, file.bytes
        );
    };
    match crate::frontmatter::describe_frontmatter_violation(content) {
        Some(violation) => format!(
            "\n{} — frontmatter invalid: {violation}\n{}\n",
            file.path,
            content.trim()
        ),
        None => {
            let block = Block::parse(file.path.clone(), content);
            format!(
                "\n{} — {}\n{}\n",
                file.path,
                block.description.unwrap_or_default(),
                block.body.trim()
            )
        }
    }
}

fn path_list(files: &[&CommittedFile]) -> String {
    if files.is_empty() {
        return "(none)\n".to_owned();
    }
    let mut out = String::new();
    for file in files {
        out.push_str(&file.path);
        out.push('\n');
    }
    out
}

/// What the next turn projects from the committed `HEAD`, with the uncommitted changes that are
/// not part of it yet. System blocks come in the order the prompt injects them. `Err` when the
/// store has no commit.
pub fn committed_view(store: &MemoryStore) -> Result<String, String> {
    let Some(head) = store.head() else {
        return Err("Memory: this store has no commits yet; run /init".to_owned());
    };
    let files = store.committed_files()?;
    let porcelain = store.git_ok(
        &store.paths.repo,
        &["status", "--porcelain=v1", "--untracked-files=all"],
    )?;
    let changes: Vec<&str> = porcelain.lines().filter(|line| !line.is_empty()).collect();
    let tree = if changes.is_empty() {
        "clean".to_owned()
    } else {
        format!("{} uncommitted", changes.len())
    };
    let short: String = head.chars().take(8).collect();
    let mut out = format!(
        "Memory: {}\nHEAD {short}, {tree}\nRepository: {}\n",
        store.identity,
        store.paths.repo.display()
    );

    let mut system: Vec<&CommittedFile> = files
        .iter()
        .filter(|file| file.path.starts_with("system/"))
        .collect();
    system.sort_by_key(|file| slot_rank(&file.path));
    out.push_str("\nSystem memory (committed)\n");
    if system.is_empty() {
        out.push_str("(none)\n");
    }
    for file in system {
        out.push_str(&system_entry(file));
    }

    let mut external: Vec<&CommittedFile> = files
        .iter()
        .filter(|file| !file.path.starts_with("system/") && !file.path.starts_with("skills/"))
        .collect();
    external.sort_by(|left, right| left.path.cmp(&right.path));
    out.push_str("\nExternal memory (committed)\n");
    out.push_str(&path_list(&external));

    let mut skills: Vec<&CommittedFile> = files
        .iter()
        .filter(|file| file.path.starts_with("skills/"))
        .collect();
    skills.sort_by(|left, right| left.path.cmp(&right.path));
    out.push_str("\nSkills (committed)\n");
    out.push_str(&path_list(&skills));

    if !changes.is_empty() {
        out.push_str("\nUncommitted changes (not part of memory until committed)\n");
        for line in changes {
            out.push_str(line);
            out.push('\n');
        }
    }
    Ok(out.trim_end().to_owned())
}

/// A git lock file as it was when the person was asked about it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockTarget {
    path: PathBuf,
    /// The path inside the git directory, for messages.
    pub shown: String,
    length: u64,
    modified: Option<SystemTime>,
}

fn lock_candidate(repo: &Path, git_dir: &Path, raw: &str) -> PathBuf {
    let given = Path::new(raw);
    if given.is_absolute() {
        given.to_path_buf()
    } else if raw.starts_with(".git/") || raw.starts_with(".git\\") {
        repo.join(given)
    } else {
        git_dir.join(given)
    }
}

/// Resolve the argument of `/memory unlock` to a regular `*.lock` file inside `repo/.git`. The
/// parent directory is resolved first and a symbolic link is refused, so a link can never lead
/// the removal out of the git directory.
pub fn lock_target(repo: &Path, raw: &str) -> Result<LockTarget, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(UNLOCK_USAGE.to_owned());
    }
    let git_dir = repo
        .join(".git")
        .canonicalize()
        .map_err(|_| format!("{} has no .git directory", repo.display()))?;
    let candidate = lock_candidate(repo, &git_dir, raw);
    let name = candidate
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    if !name.ends_with(".lock") {
        return Err(format!(
            "{raw} is not a git lock file: its name must end in .lock"
        ));
    }
    let parent = candidate
        .parent()
        .and_then(|parent| parent.canonicalize().ok())
        .ok_or_else(|| format!("{raw}: no such directory"))?;
    if !parent.starts_with(&git_dir) {
        return Err(format!(
            "{raw} is outside the memory repository's .git directory"
        ));
    }
    let path = parent.join(&name);
    let metadata =
        std::fs::symlink_metadata(&path).map_err(|_| format!("{raw}: no such lock file"))?;
    if metadata.file_type().is_symlink() {
        return Err(format!("{raw} is a symbolic link; a link is never removed"));
    }
    if !metadata.is_file() {
        return Err(format!("{raw} is not a regular file"));
    }
    let shown = path.strip_prefix(&git_dir).map_or_else(
        |_| path.to_string_lossy().into_owned(),
        |relative| relative.to_string_lossy().replace('\\', "/"),
    );
    Ok(LockTarget {
        path,
        shown,
        length: metadata.len(),
        modified: metadata.modified().ok(),
    })
}

/// Remove the lock file once more checks pass: it must be unchanged since `target` was resolved,
/// and no live process may hold one of the memory store's own locks (a write in flight could be
/// the owner of the git lock). `Err` says why the file was kept.
pub fn remove_lock(store: &MemoryStore, target: &LockTarget) -> Result<String, String> {
    let current = lock_target(&store.paths.repo, &target.shown)?;
    if current != *target {
        return Err(format!(
            "{} changed since it was shown, so it was kept",
            target.shown
        ));
    }
    let holders = crate::memory_doctor::live_lock_holders(store);
    if !holders.is_empty() {
        return Err(format!(
            "{} was kept: a live process holds memory locks ({})",
            target.shown,
            holders.join(", ")
        ));
    }
    std::fs::remove_file(&target.path).map_err(|error| format!("{}: {error}", target.shown))?;
    Ok(format!("Removed {}.", target.shown))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(dir: &Path) -> MemoryStore {
        let store = MemoryStore::new(dir, "proj-12345678");
        store.open().expect("open");
        store
    }

    fn commit_note(store: &MemoryStore, path: &str, text: &str) {
        let target = store.paths.repo.join(path);
        std::fs::create_dir_all(target.parent().expect("parent")).expect("dirs");
        std::fs::write(&target, text).expect("write");
        store
            .commit_paths(&[path.to_owned()], &format!("add {path}"))
            .expect("commit");
    }

    fn lock_file(store: &MemoryStore, relative: &str, text: &str) -> PathBuf {
        let path = store.paths.repo.join(".git").join(relative);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
        std::fs::write(&path, text).expect("lock file");
        path
    }

    #[test]
    fn the_view_lists_system_blocks_in_prompt_order_with_their_descriptions() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let view = committed_view(&store).expect("view");
        assert!(view.starts_with("Memory: proj-12345678\nHEAD "), "{view}");
        assert!(
            view.contains("system/persona.md — Persona - who I am"),
            "{view}"
        );
        let position = |needle: &str| view.find(needle).unwrap_or_else(|| panic!("{needle}"));
        assert!(position("system/persona.md —") < position("system/human.md —"));
        assert!(position("system/human.md —") < position("system/boundaries.md —"));
        assert!(position("system/boundaries.md —") < position("system/self-aware.md —"));
        assert!(view.contains("This file describes who you are"), "{view}");
    }

    #[test]
    fn external_memory_and_skills_are_listed_by_path() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        commit_note(
            &store,
            "notes/build.md",
            "---\ndescription: Build notes\n---\nUse the local script.\n",
        );
        let view = committed_view(&store).expect("view");
        let external = view.find("External memory (committed)").expect("external");
        let skills = view.find("Skills (committed)").expect("skills");
        let note = view.find("notes/build.md").expect("note");
        assert!(external < note && note < skills, "{view}");
        assert!(
            view[skills..].contains("skills/memory-discipline/SKILL.md"),
            "{view}"
        );
        assert!(
            !view.contains("Use the local script."),
            "bodies stay out of the index"
        );
    }

    #[test]
    fn uncommitted_changes_are_counted_and_listed() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        std::fs::create_dir_all(store.paths.repo.join("notes")).expect("notes");
        std::fs::write(store.paths.repo.join("notes/loose.md"), "loose\n").expect("write");
        let view = committed_view(&store).expect("view");
        assert!(view.contains("1 uncommitted"), "{view}");
        assert!(view.contains("?? notes/loose.md"), "{view}");
    }

    #[test]
    fn a_system_file_with_broken_frontmatter_shows_a_marker_and_its_raw_text() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        commit_note(&store, "system/extra.md", "plain text without a header\n");
        let view = committed_view(&store).expect("view");
        assert!(
            view.contains("system/extra.md — frontmatter invalid"),
            "{view}"
        );
        assert!(view.contains("plain text without a header"), "{view}");
    }

    #[test]
    fn a_store_without_a_commit_has_no_view_and_names_init() {
        let dir = tempfile::tempdir().expect("dir");
        let store = MemoryStore::new(dir.path(), "proj-12345678");
        std::fs::create_dir_all(&store.paths.repo).expect("repo");
        store
            .git_ok(&store.paths.repo, &["init", "-q"])
            .expect("init");
        let error = committed_view(&store).expect_err("no commit");
        assert!(error.contains("/init"), "{error}");
    }

    #[test]
    fn only_a_regular_lock_file_inside_the_git_directory_is_a_target() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let repo = &store.paths.repo;
        assert!(lock_target(repo, "").is_err());
        let not_a_lock = lock_target(repo, "system/persona.md").expect_err("not a lock");
        assert!(not_a_lock.contains(".lock"), "{not_a_lock}");
        let outside = lock_target(repo, "../outside.lock").expect_err("outside the git dir");
        assert!(outside.contains(".git"), "{outside}");
        assert!(
            lock_target(repo, ".git/index.lock").is_err(),
            "no such file yet"
        );

        let index = lock_file(&store, "index.lock", "");
        for form in [
            ".git/index.lock".to_owned(),
            "index.lock".to_owned(),
            index.to_string_lossy().into_owned(),
        ] {
            let target = lock_target(repo, &form).expect(&form);
            assert_eq!(target.shown, "index.lock");
        }
        let nested = lock_file(&store, "refs/heads/main.lock", "abc");
        assert!(nested.is_file());
        assert_eq!(
            lock_target(repo, "refs/heads/main.lock")
                .expect("nested")
                .shown,
            "refs/heads/main.lock"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symbolic_link_lock_is_never_a_target() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let victim = dir.path().join("victim.txt");
        std::fs::write(&victim, "keep me").expect("victim");
        std::os::unix::fs::symlink(&victim, store.paths.repo.join(".git/link.lock"))
            .expect("symlink");
        let error = lock_target(&store.paths.repo, "link.lock").expect_err("a link");
        assert!(error.contains("symbolic link"), "{error}");
        assert!(victim.exists());
    }

    #[test]
    fn an_unchanged_lock_is_removed() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let path = lock_file(&store, "index.lock", "");
        let target = lock_target(&store.paths.repo, "index.lock").expect("target");
        assert_eq!(
            remove_lock(&store, &target),
            Ok("Removed index.lock.".to_owned())
        );
        assert!(!path.exists());
    }

    #[test]
    fn a_lock_that_changed_since_the_prompt_is_kept() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let path = lock_file(&store, "index.lock", "");
        let target = lock_target(&store.paths.repo, "index.lock").expect("target");
        std::fs::write(&path, "a git process wrote this").expect("rewrite");
        let error = remove_lock(&store, &target).expect_err("changed");
        assert!(error.contains("changed"), "{error}");
        assert!(path.exists());
    }

    #[test]
    fn a_lock_is_kept_while_a_live_process_holds_a_memory_lock() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let path = lock_file(&store, "HEAD.lock", "");
        let target = lock_target(&store.paths.repo, "HEAD.lock").expect("target");
        let held = store.writer_lock("test").expect("writer lock");
        let error = remove_lock(&store, &target).expect_err("a live holder");
        assert!(error.contains("live process"), "{error}");
        assert!(path.exists());
        drop(held);
        assert!(remove_lock(&store, &target).is_ok());
        assert!(!path.exists());
    }
}
