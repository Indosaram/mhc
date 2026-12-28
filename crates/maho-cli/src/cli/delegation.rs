//! The subagent delegation tools (`maho-task`): `task`,
//! `task_output`, `task_list`, `task_resume`, `task_cancel`, `task_send`, `/tasks` and
//! `/task-kill`. Children run as `mhc -p` processes of the current executable. Two addons ride on
//! the same runner: `workflow` (`maho-workflow`: a
//! dependency graph of delegated tasks run in waves, with `/dag`) and `workpool`
//! (`maho-workpool`).
//! Isolated tasks (`isolated: true` or `task.isolation.enabled`) run in a git worktree (or a copy
//! outside git) under `$MAHO_WORKTREE_DIR` or `<agent dir>/wt` (`maho-isolation`). Team runs
//! (`team_*` tools, `/team`) and tmux/cmux panes for delegated tasks come from `maho-team`
//! (`cli/team_view.rs`).
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

/// Models with usable credentials (`models.json` + `auth.json`, offline), read on a helper thread
/// because the caller is already inside the async runtime. `None` when they could not be read.
fn read_available_models() -> Option<Vec<String>> {
    std::thread::spawn(|| super::doctor::available_models().ok().flatten())
        .join()
        .ok()
        .flatten()
}

/// What the models depend on in one credential file: its modification time and length, `None`
/// when the file is absent (or its metadata cannot be read).
type FileStamp = Option<(Option<SystemTime>, u64)>;

fn file_stamp(file: &Path) -> FileStamp {
    let metadata = std::fs::metadata(file).ok()?;
    Some((metadata.modified().ok(), metadata.len()))
}

/// The models of the last read, with the stamps of the files taken before it.
struct Kept {
    stamps: Vec<FileStamp>,
    models: Vec<String>,
}

/// `read`, asked again only when one of `files` has changed since the last answer (modification
/// time or length), so a login made since still shows up. A read builds a model runtime, and under
/// `task.allowedProviders` the delegation tools ask for the models more than once per launch; files
/// that have not changed give the same answer. A read that fails is not kept.
fn read_when_changed(
    files: Vec<PathBuf>,
    read: impl Fn() -> Option<Vec<String>> + Send + Sync + 'static,
) -> maho_task::extension::ModelLister {
    let cache: Mutex<Option<Kept>> = Mutex::new(None);
    Arc::new(move || {
        // Held across the read, so launches that overlap wait for one read, not one each.
        let mut cached = cache.lock().unwrap_or_else(PoisonError::into_inner);
        // Taken before the read: a file that changes while it runs is seen by the next call.
        let stamps: Vec<FileStamp> = files.iter().map(|file| file_stamp(file)).collect();
        if let Some(kept) = &*cached
            && kept.stamps == stamps
        {
            return kept.models.clone();
        }
        let Some(models) = read() else {
            return Vec::new();
        };
        *cached = Some(Kept {
            stamps,
            models: models.clone(),
        });
        models
    })
}

/// The isolation backend: isolations live under `$MAHO_WORKTREE_DIR` or `<agent dir>/wt`.
/// Isolations left behind by processes that are gone are swept on a helper thread.
pub fn isolation(agent_dir: &std::path::Path) -> maho_isolation::TaskIsolation {
    let isolation = maho_isolation::TaskIsolation::new(maho_isolation::base_dir(Some(agent_dir)));
    let sweeper = isolation.clone();
    let _ = std::thread::Builder::new()
        .name("isolation-sweep".into())
        .spawn(move || sweeper.clear_stale(false));
    isolation
}

/// The agy tool set, whose subagents are tasks of this same runner.
pub fn agy_tools() -> maho_ext_agy_tools::AgyTools {
    let agent_dir = PathBuf::from(maho_core::config::get_agent_dir());
    maho_ext_agy_tools::AgyTools {
        tasks: extension(),
        inboxes: maho_gateway::Store::new(maho_gateway::default_root(&agent_dir, &|key| {
            std::env::var(key).ok()
        })),
    }
}

/// The delegation extension for this process.
pub fn extension() -> maho_task::TaskExtension {
    let agent_dir = PathBuf::from(maho_core::config::get_agent_dir());
    let skill_roots: Vec<PathBuf> = std::iter::once(agent_dir.join("skills"))
        .chain(maho_skills::bundled_skills_root())
        .collect();
    let workpool = maho_workpool::WorkpoolAddon {
        agent_dir: Some(agent_dir.clone()),
    };
    let runner = maho_task::ProcessRunner::current_exe()
        .unwrap_or_else(|_| maho_task::ProcessRunner::new("mhc"));
    let panes = super::team_view::pane_observer();
    maho_task::TaskExtension {
        isolation: Some(Arc::new(isolation(&agent_dir))),
        agent_dir: Some(agent_dir),
        runner: Arc::new(runner),
        available_models: read_when_changed(
            vec![
                PathBuf::from(maho_core::config::get_auth_path()),
                PathBuf::from(maho_core::config::get_models_path()),
            ],
            read_available_models,
        ),
        observers: vec![Arc::clone(&panes) as Arc<dyn maho_task::TaskObserver>],
        hooks: maho_lsp::hooks::HookChain::default(),
        addons: vec![
            Arc::new(super::team_view::addon(panes)),
            Arc::new(maho_workflow::WorkflowAddon { skill_roots }),
            Arc::new(workpool),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    /// The delegation tools ask for the models more than once per launch under
    /// `task.allowedProviders`: credential files that have not changed are not read again, and one
    /// that has (a login) is.
    #[test]
    fn the_models_are_read_again_only_after_a_credential_file_changed() {
        let dir = tempfile::tempdir().expect("tmp");
        let auth = dir.path().join("auth.json");
        let models = dir.path().join("models.json");
        let reads = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&reads);
        let lister = read_when_changed(vec![auth.clone(), models.clone()], move || {
            let read = counted.fetch_add(1, Ordering::SeqCst) + 1;
            Some(vec![format!("p/m{read}")])
        });
        // Neither file exists: the first call reads, the second is answered from memory.
        assert_eq!(lister(), ["p/m1"]);
        assert_eq!(lister(), ["p/m1"]);
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        // A login rewrites auth.json.
        std::fs::write(&auth, r#"{"p":{"type":"api_key","key":"k"}}"#).expect("auth");
        assert_eq!(lister(), ["p/m2"]);
        assert_eq!(lister(), ["p/m2"]);
        // models.json appears.
        std::fs::write(&models, "{}").expect("models");
        assert_eq!(lister(), ["p/m3"]);
        assert_eq!(lister(), ["p/m3"]);
        // A different modification time alone counts, whatever the length.
        let file = std::fs::File::options()
            .write(true)
            .open(&models)
            .expect("open");
        file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000))
            .expect("touch");
        assert_eq!(lister(), ["p/m4"]);
        assert_eq!(lister(), ["p/m4"]);
        assert_eq!(reads.load(Ordering::SeqCst), 4);
    }

    /// A read that fails (no model runtime) is not kept: the next call asks again.
    #[test]
    fn a_failed_read_is_not_kept() {
        let reads = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&reads);
        let lister = read_when_changed(Vec::new(), move || {
            (counted.fetch_add(1, Ordering::SeqCst) > 0).then(|| vec!["p/m".to_owned()])
        });
        assert!(lister().is_empty());
        assert_eq!(lister(), ["p/m"]);
        assert_eq!(lister(), ["p/m"]);
        assert_eq!(reads.load(Ordering::SeqCst), 2);
    }
}
