//! Recovering a memory repository that was left with uncommitted edits.
//!
//! Every legitimate writer of the memory repository commits at once (`memory_apply_patch`, the
//! facts lane, the reflection merge), so an uncommitted change there leaked from somewhere: a
//! child that wrote past its worktree, or a process that died between writing and committing.
//! Nothing else ever commits it, and a reflection whose merge meets a dirty path is thrown away
//! after its model run. One leaked `system/self-aware.md` made every reflection for a week spend
//! about a million tokens and discard the result. Reflection therefore settles the repository
//! before it launches a child: a stale, valid leak is committed, and anything else holds the run
//! back before it costs a model call.
use std::collections::BTreeSet;
use std::path::Path;
use std::time::{Duration, SystemTime};

use crate::engine::MemoryStore;
use crate::git_status::{Change, StatusEntry};

/// How long a changed file must stay untouched before it counts as leaked: a person may be editing
/// a memory file by hand, and a fresh edit is theirs to commit.
pub const RECOVERY_AGE: Duration = Duration::from_secs(10 * 60);

const RECOVERY_MESSAGE: &str =
    "recover: commit leaked memory edits\n\nGenerated-By: memory recovery";

/// The state of the memory repository's working tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParentState {
    Clean,
    /// Leaked edits that were committed.
    Recovered {
        paths: Vec<String>,
    },
    /// Every changed path, when at least one of them cannot be recovered.
    Dirty {
        paths: Vec<String>,
    },
}

/// Inspect the memory repository; commit leaked edits that are stale and valid; report the rest.
///
/// Either every change is committed or none is: a partial commit could not unblock a reflection
/// and would hide which state the repository is in.
pub fn settle_parent(store: &MemoryStore, now: SystemTime) -> Result<ParentState, String> {
    let repo = &store.paths.repo;
    let entries = store.status_in(repo, &[])?;
    if entries.is_empty() {
        return Ok(ParentState::Clean);
    }
    // A checkout with other line endings is no change of anybody.
    let entries = if store.line_ending_changes()?.is_empty() {
        entries
    } else {
        let _guard = store.writer_lock("memory-line-endings")?;
        store.restore_line_endings()?;
        store.status_in(repo, &[])?
    };
    if entries.is_empty() {
        return Ok(ParentState::Clean);
    }
    if !all_recoverable(store, repo, &entries, now) {
        return Ok(ParentState::Dirty {
            paths: paths_of(&entries),
        });
    }
    let _guard = store.writer_lock("memory-dirty-recovery")?;
    // A writer may have committed, or added a change, while the lock was free.
    let entries = store.status_in(repo, &[])?;
    if entries.is_empty() {
        return Ok(ParentState::Clean);
    }
    let paths = paths_of(&entries);
    if !all_recoverable(store, repo, &entries, now) {
        return Ok(ParentState::Dirty { paths });
    }
    store.commit_paths_in(repo, &paths, RECOVERY_MESSAGE)?;
    Ok(ParentState::Recovered { paths })
}

fn paths_of(entries: &[StatusEntry]) -> Vec<String> {
    let paths: BTreeSet<String> = entries
        .iter()
        .flat_map(|entry| std::iter::once(entry.path.clone()).chain(entry.from.clone()))
        .collect();
    paths.into_iter().collect()
}

/// Whether every change is a file that still holds content under a memory home, has not been
/// touched for [`RECOVERY_AGE`], and passes the checks a reflection's own changes must pass.
fn all_recoverable(
    store: &MemoryStore,
    repo: &Path,
    entries: &[StatusEntry],
    now: SystemTime,
) -> bool {
    let mut paths = BTreeSet::new();
    for entry in entries {
        if !recoverable_change(entry) || !under_home(&entry.path) {
            return false;
        }
        if crate::engine_tools::confined(repo, &entry.path).is_err()
            || crate::engine_tools::read_only(store, repo, &entry.path)
        {
            return false;
        }
        let stale = std::fs::metadata(repo.join(&entry.path))
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age >= RECOVERY_AGE);
        if !stale {
            return false;
        }
        paths.insert(entry.path.clone());
    }
    crate::engine_tools::validate_results(repo, &paths).is_empty()
}

/// A change that adds or rewrites one file's content. A deletion, rename, copy or merge conflict
/// is not something a leaked write produces, so it is left to a person.
fn recoverable_change(entry: &StatusEntry) -> bool {
    entry.from.is_none()
        && ![entry.index, entry.worktree].iter().any(|change| {
            matches!(
                change,
                Change::Deleted | Change::Renamed | Change::Copied | Change::Unmerged
            )
        })
}

fn under_home(path: &str) -> bool {
    path.split_once('/').is_some_and(|(home, rest)| {
        !rest.is_empty() && crate::reflection_lane::MEMORY_HOMES.contains(&home)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(dir: &Path) -> MemoryStore {
        let store = MemoryStore::new(dir, "proj-12345678");
        store.open().expect("open");
        store
    }

    fn write(store: &MemoryStore, path: &str, text: &str) -> SystemTime {
        let target = store.paths.repo.join(path);
        std::fs::create_dir_all(target.parent().expect("parent")).expect("dir");
        std::fs::write(&target, text).expect("write");
        std::fs::metadata(&target)
            .and_then(|metadata| metadata.modified())
            .expect("mtime")
    }

    fn head(store: &MemoryStore) -> String {
        store
            .git_ok(&store.paths.repo, &["rev-parse", "HEAD"])
            .expect("head")
    }

    fn dirty(store: &MemoryStore) -> bool {
        !store
            .status_in(&store.paths.repo, &[])
            .expect("status")
            .is_empty()
    }

    const NOTE: &str = "---\ndescription: a leaked note\n---\nLeaked.\n";

    #[test]
    fn a_clean_repository_is_clean() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        assert_eq!(
            settle_parent(&store, SystemTime::now()),
            Ok(ParentState::Clean)
        );
    }

    #[test]
    fn a_checkout_with_other_line_endings_is_restored_and_not_committed() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let before = head(&store);
        let seed = "system/human.md";
        let committed = store.committed_text(seed).expect("seed");
        write(&store, seed, &committed.replace('\n', "\r\n"));
        assert!(dirty(&store));

        assert_eq!(
            settle_parent(&store, SystemTime::now()),
            Ok(ParentState::Clean)
        );

        assert_eq!(head(&store), before);
        let on_disk = std::fs::read_to_string(store.paths.repo.join(seed)).expect("read");
        assert_eq!(on_disk, committed);
    }

    #[test]
    fn a_stale_valid_leak_is_committed() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let before = head(&store);
        let written = write(&store, "notes/leak.md", NOTE);
        assert_eq!(
            settle_parent(&store, written + RECOVERY_AGE),
            Ok(ParentState::Recovered {
                paths: vec!["notes/leak.md".to_owned()]
            })
        );
        assert!(!dirty(&store));
        assert_ne!(head(&store), before);
    }

    #[test]
    fn a_fresh_edit_is_left_alone() {
        let dir = tempfile::tempdir().expect("dir");
        let store = store(dir.path());
        let before = head(&store);
        let written = write(&store, "notes/leak.md", NOTE);
        assert_eq!(
            settle_parent(&store, written + Duration::from_secs(1)),
            Ok(ParentState::Dirty {
                paths: vec!["notes/leak.md".to_owned()]
            })
        );
        assert!(dirty(&store));
        assert_eq!(head(&store), before);
    }

    #[test]
    fn a_leak_outside_the_homes_or_failing_validation_blocks_everything() {
        for (path, text) in [
            ("stray.md", NOTE),
            ("notes/no-description.md", "No frontmatter.\n"),
        ] {
            let dir = tempfile::tempdir().expect("dir");
            let store = store(dir.path());
            let before = head(&store);
            write(&store, "notes/leak.md", NOTE);
            let written = write(&store, path, text);
            let mut paths = vec!["notes/leak.md".to_owned(), path.to_owned()];
            paths.sort();
            assert_eq!(
                settle_parent(&store, written + RECOVERY_AGE),
                Ok(ParentState::Dirty { paths }),
                "{path}"
            );
            assert_eq!(head(&store), before, "{path}");
        }
    }
}
