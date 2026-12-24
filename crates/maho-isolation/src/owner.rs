//! Ownership of isolation directories and cleanup of stale ones. Port of the MIT oh-my-pi
//! `task/isolation-ownership.ts` (owner marker with pid and process start token, liveness check);
//! the stale sweep follows its `worktree clear` rule (live owners are never touched).
use crate::backend::BackendKind;
use maho_support::process_probe::{ProcessProbe, probe};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Marker file inside each isolation base directory.
pub const OWNER_FILE: &str = ".mhc-isolation-owner.json";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Owner {
    pub pid: u32,
    pub id: String,
    /// Repository (or directory) the isolation was made from.
    pub source: PathBuf,
    /// `worktree`, `copy`, or a copy-on-write backend label (`btrfs`, `reflink`, ...).
    pub backend: String,
    #[serde(
        rename = "startToken",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub start_token: Option<String>,
}

/// An identifier of when `pid` started, so a recycled pid is not mistaken for the owner; `None`
/// when no such process runs or the system does not tell.
pub fn process_start_token(pid: u32) -> Option<String> {
    match probe(pid) {
        ProcessProbe::Alive { start, .. } => start,
        ProcessProbe::Dead | ProcessProbe::Unknown => None,
    }
}

/// Writes the marker for this process.
///
/// # Errors
/// The marker could not be written.
pub fn write_owner(base: &Path, id: &str, source: &Path, backend: &str) -> std::io::Result<()> {
    let pid = std::process::id();
    let owner = Owner {
        pid,
        id: id.to_owned(),
        source: source.to_path_buf(),
        backend: backend.to_owned(),
        start_token: process_start_token(pid),
    };
    std::fs::write(base.join(OWNER_FILE), serde_json::to_vec(&owner)?)
}

/// Holds the isolation root's slot lock until dropped. Checking who owns a slot and then clearing
/// or claiming it is one step only under this lock: otherwise two processes can both find a dead
/// owner, and the slower one deletes the directory the faster one just claimed.
///
/// # Errors
/// The lock file could not be opened or locked.
pub(crate) fn lock_slots(root: &Path) -> std::io::Result<std::fs::File> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(root.join(".slots.lock"))?;
    file.lock()?;
    Ok(file)
}

pub fn read_owner(base: &Path) -> Option<Owner> {
    serde_json::from_slice(&std::fs::read(base.join(OWNER_FILE)).ok()?).ok()
}

/// Whether the marker in `base` names a process that is still running (unknown = alive).
pub fn has_live_owner(base: &Path) -> bool {
    let Some(owner) = read_owner(base) else {
        return false;
    };
    if owner.pid == 0 {
        return false;
    }
    match probe(owner.pid) {
        ProcessProbe::Dead => false,
        ProcessProbe::Alive {
            start: Some(current),
            ..
        } => owner.start_token.is_none_or(|recorded| recorded == current),
        ProcessProbe::Alive { start: None, .. } | ProcessProbe::Unknown => true,
    }
}

/// Removes the view at `merged` the way the backend in its marker needs.
pub(crate) fn release(owner: &Owner, merged: &Path) {
    let kind = BackendKind::from_label(&owner.backend).unwrap_or(BackendKind::Copy);
    crate::backend::stop(kind, &owner.source, merged);
}

/// Removes the isolation directory `base`. The marker goes after the view, so that an interrupted
/// or failed removal can be taken up again by whoever finds the directory.
///
/// # Errors
/// Something could not be removed; the marker is still there when the view is.
pub(crate) fn remove_slot(base: &Path) -> std::io::Result<()> {
    crate::tree::remove_existing(&base.join(crate::MERGED_DIR))?;
    crate::tree::remove_existing(base)
}

fn recently_modified(path: &Path) -> bool {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.elapsed().ok())
        .is_none_or(|age| age < std::time::Duration::from_secs(600))
}

/// Removes every isolation under `root` whose owner is gone; retained isolations
/// (`*.retained-*`) only when `include_retained`. Returns the removed directories.
pub fn clear_stale(root: &Path, include_retained: bool) -> Vec<PathBuf> {
    let mut removed = Vec::new();
    let Ok(entries) = std::fs::read_dir(root) else {
        return removed;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        if !name.starts_with('t') || !path.is_dir() {
            continue;
        }
        if name.contains(".retained-") && !include_retained {
            continue;
        }
        // One slot at a time, so a sweep of many leftovers does not hold up a starting task.
        let Ok(_slots) = lock_slots(root) else {
            return removed;
        };
        if has_live_owner(&path) {
            continue;
        }
        let owner = read_owner(&path);
        // A directory without a marker may be one being created right now (the marker is
        // written just after the directory); leave young ones alone.
        if owner.is_none() && recently_modified(&path) {
            continue;
        }
        let merged = path.join(crate::MERGED_DIR);
        if let Some(owner) = owner {
            release(&owner, &merged);
        }
        if remove_slot(&path).is_ok() {
            removed.push(path);
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pid alone does not make an owner: a leftover whose pid went to another process is swept,
    /// one whose recorded start is this process's is not, and neither is one without a start.
    #[test]
    fn a_marker_of_an_earlier_process_with_the_same_pid_is_stale() {
        let root = tempfile::tempdir().expect("tempdir");
        let slot = |name: &str, token: Option<&str>| {
            let base = root.path().join(name);
            std::fs::create_dir_all(&base).expect("mkdir");
            let owner = Owner {
                pid: std::process::id(),
                id: name.into(),
                source: root.path().to_path_buf(),
                backend: "copy".into(),
                start_token: token.map(str::to_owned),
            };
            std::fs::write(
                base.join(OWNER_FILE),
                serde_json::to_vec(&owner).expect("json"),
            )
            .expect("write");
            base
        };
        let own = process_start_token(std::process::id()).expect("this system tells the start");
        let live = slot("tlive", Some(&own));
        let untold = slot("tuntold", None);
        let reused = slot("treused", Some(&format!("{own}0")));
        assert_eq!(clear_stale(root.path(), true), vec![reused]);
        assert!(live.exists() && untold.exists());
    }

    #[test]
    fn marker_liveness_and_sweep() {
        let root = tempfile::tempdir().expect("tempdir");
        let live = root.path().join("tlive");
        let dead = root.path().join("tdead");
        let kept = root.path().join("tdead.retained-1-2");
        for dir in [&live, &dead, &kept] {
            std::fs::create_dir_all(dir.join("m")).expect("mkdir");
        }
        write_owner(&live, "a", root.path(), "copy").expect("owner");
        assert!(read_owner(&live).is_some_and(|owner| owner.start_token.is_some()));
        assert!(has_live_owner(&live));
        let dead_owner = Owner {
            pid: u32::MAX - 7,
            id: "b".into(),
            source: root.path().to_path_buf(),
            backend: "copy".into(),
            start_token: None,
        };
        std::fs::write(
            dead.join(OWNER_FILE),
            serde_json::to_vec(&dead_owner).expect("json"),
        )
        .expect("write");
        std::fs::write(
            kept.join(OWNER_FILE),
            serde_json::to_vec(&dead_owner).expect("json"),
        )
        .expect("write");
        assert!(!has_live_owner(&dead));
        let removed = clear_stale(root.path(), false);
        assert_eq!(removed, vec![dead.clone()]);
        assert!(live.exists() && kept.exists() && !dead.exists());
        assert_eq!(clear_stale(root.path(), true), vec![kept.clone()]);
        // A fresh directory without a marker (being created) is left alone.
        let fresh = root.path().join("tfresh");
        std::fs::create_dir_all(&fresh).expect("mkdir");
        assert!(clear_stale(root.path(), true).is_empty());
        assert!(fresh.exists());
    }
}
