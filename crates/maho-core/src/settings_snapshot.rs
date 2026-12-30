//! Stamp-cached read-only view of the settings that `SettingsManager::create` loads (mhc-only).
//!
//! Extension hooks that only read a setting on every prompt used to build a fresh
//! `SettingsManager`, reading and parsing the global settings, the project settings and
//! `state.json` each time. [`load_settings_snapshot`] keeps the last load per (cwd, agent dir,
//! home dir, project trust) and reuses it while every file that load could have read keeps its
//! modification time and length.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use crate::settings_manager::{
    Settings, SettingsManager, SettingsScope, get_settings_directory, todo_first_turn_plan,
};

/// The global, project and merged settings of one `SettingsManager::create` load.
pub struct SettingsSnapshot {
    global: Settings,
    project: Settings,
    merged: Settings,
    global_load_error: Option<String>,
    project_load_error: Option<String>,
}

impl SettingsSnapshot {
    pub fn get(&self) -> &Settings {
        &self.merged
    }

    pub fn get_global(&self) -> &Settings {
        &self.global
    }

    pub fn get_project(&self) -> &Settings {
        &self.project
    }

    /// Same as `SettingsManager::global_settings_load_error`.
    pub fn global_settings_load_error(&self) -> Option<&str> {
        self.global_load_error.as_deref()
    }

    /// Same as `SettingsManager::project_settings_load_error`.
    pub fn project_settings_load_error(&self) -> Option<&str> {
        self.project_load_error.as_deref()
    }

    /// Same as `SettingsManager::get_todo_first_turn_plan`.
    pub fn get_todo_first_turn_plan(&self, preset_default: &'static str) -> &'static str {
        todo_first_turn_plan(&self.merged, preset_default)
    }
}

/// A file's modification time and length, or that it does not exist.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FileStamp {
    Absent,
    Present { modified: SystemTime, len: u64 },
}

/// `None` when the file cannot be stamped (an error other than not-found), so it is never cached.
fn file_stamp(path: &Path) -> Option<FileStamp> {
    match std::fs::metadata(path) {
        Ok(metadata) => Some(FileStamp::Present {
            modified: metadata.modified().ok()?,
            len: metadata.len(),
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(FileStamp::Absent),
        Err(_) => None,
    }
}

/// Every file `SettingsManager::create` can read for these inputs: both settings formats of the
/// global directory, its `state.json`, and both formats of the nearest project config directory
/// when the project is trusted. The project directory is resolved again on each call, so a config
/// directory created in a parent between calls moves the stamp too.
fn source_files(cwd: &str, agent_dir: &str, home_dir: &str, project_trusted: bool) -> Vec<PathBuf> {
    let global = PathBuf::from(get_settings_directory(
        cwd,
        agent_dir,
        SettingsScope::Global,
        home_dir,
    ));
    let mut files = vec![
        global.join("settings.jsonc"),
        global.join("settings.json"),
        global.join("state.json"),
    ];
    if project_trusted {
        let project = PathBuf::from(get_settings_directory(
            cwd,
            agent_dir,
            SettingsScope::Project,
            home_dir,
        ));
        files.push(project.join("settings.jsonc"));
        files.push(project.join("settings.json"));
    }
    files
}

/// A file modified this close to the load could be rewritten again within the same timestamp
/// tick with the same length; such a load is not kept.
const SETTLE: Duration = Duration::from_secs(2);

fn settled(stamps: &[(PathBuf, FileStamp)], started: SystemTime) -> bool {
    stamps.iter().all(|(_, stamp)| match stamp {
        FileStamp::Absent => true,
        FileStamp::Present { modified, .. } => started
            .duration_since(*modified)
            .is_ok_and(|age| age >= SETTLE),
    })
}

type SnapshotKey = (String, String, String, bool);
type StampedSnapshot = (Vec<(PathBuf, FileStamp)>, Arc<SettingsSnapshot>);

static SNAPSHOTS: LazyLock<Mutex<HashMap<SnapshotKey, StampedSnapshot>>> =
    LazyLock::new(Default::default);

/// The settings `SettingsManager::create(cwd, agent_dir, home_dir, project_trusted)` would load.
/// The files are read and parsed again only when one of them changed since the last load.
// PERF-DIVERGENCE(packages/coding-agent/src/core/settings-manager.ts): per-prompt extension hooks
// built a fresh SettingsManager (read and parse of the global settings, the project settings and
// state.json); they now reuse the last load while every file it could have read keeps its stamp.
pub fn load_settings_snapshot(
    cwd: &str,
    agent_dir: &str,
    home_dir: &str,
    project_trusted: bool,
) -> Arc<SettingsSnapshot> {
    let started = SystemTime::now();
    let stamps = source_files(cwd, agent_dir, home_dir, project_trusted)
        .into_iter()
        .map(|path| file_stamp(&path).map(|stamp| (path, stamp)))
        .collect::<Option<Vec<_>>>();
    let key = (
        cwd.to_owned(),
        agent_dir.to_owned(),
        home_dir.to_owned(),
        project_trusted,
    );
    {
        let cache = SNAPSHOTS.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(stamps) = &stamps
            && let Some((cached, snapshot)) = cache.get(&key)
            && cached == stamps
        {
            return Arc::clone(snapshot);
        }
    }
    let manager = SettingsManager::create(cwd, agent_dir, home_dir, project_trusted);
    let snapshot = Arc::new(SettingsSnapshot {
        global: manager.get_global().clone(),
        project: manager.get_project().clone(),
        merged: manager.get().clone(),
        global_load_error: manager.global_settings_load_error().map(str::to_owned),
        project_load_error: manager.project_settings_load_error().map(str::to_owned),
    });
    // A failed load is never kept: a lock or read error need not recur with unchanged stamps.
    let loaded = snapshot.global_load_error.is_none() && snapshot.project_load_error.is_none();
    let mut cache = SNAPSHOTS.lock().unwrap_or_else(PoisonError::into_inner);
    match stamps.filter(|stamps| loaded && settled(stamps, started)) {
        Some(stamps) => {
            cache.insert(key, (stamps, Arc::clone(&snapshot)));
        }
        None => {
            cache.remove(&key);
        }
    }
    snapshot
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_aged(path: &Path, content: &str, age_secs: u64) {
        std::fs::write(path, content).expect("write");
        std::fs::File::options()
            .write(true)
            .open(path)
            .and_then(|file| file.set_modified(SystemTime::now() - Duration::from_secs(age_secs)))
            .expect("set mtime");
    }

    #[test]
    fn a_snapshot_is_reused_until_a_settings_file_changes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let agent = tmp.path().join("agent");
        let project = tmp.path().join("project");
        let project_config = project.join(crate::config::config_dir_name());
        std::fs::create_dir_all(&agent).expect("mkdir agent");
        std::fs::create_dir_all(&project_config).expect("mkdir project");
        let home = tmp.path().to_string_lossy().into_owned();
        let cwd = project.to_string_lossy().into_owned();
        let agent = agent.to_string_lossy().into_owned();
        let global = Path::new(&agent).join("settings.json");
        write_aged(&global, r#"{"promptPreset":"auto"}"#, 60);
        write_aged(
            &project_config.join("settings.json"),
            r#"{"todo":{"firstTurnPlan":"off"}}"#,
            60,
        );

        let first = load_settings_snapshot(&cwd, &agent, &home, true);
        assert_eq!(first.get_global()["promptPreset"], "auto");
        assert_eq!(first.get_todo_first_turn_plan("force"), "off");
        let fresh = SettingsManager::create(&cwd, &agent, &home, true);
        assert_eq!(first.get(), fresh.get());
        assert_eq!(first.get_project(), fresh.get_project());
        assert!(Arc::ptr_eq(
            &first,
            &load_settings_snapshot(&cwd, &agent, &home, true)
        ));

        write_aged(&global, r#"{"promptPreset":"gpt-5.5"}"#, 30);
        let edited = load_settings_snapshot(&cwd, &agent, &home, true);
        assert_eq!(edited.get_global()["promptPreset"], "gpt-5.5");

        let untrusted = load_settings_snapshot(&cwd, &agent, &home, false);
        assert!(untrusted.get_project().is_empty());
        assert_eq!(untrusted.get_todo_first_turn_plan("force"), "force");
    }

    #[test]
    fn a_failed_load_reports_its_error_and_is_not_kept() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let agent = tmp.path().to_string_lossy().into_owned();
        write_aged(&tmp.path().join("settings.json"), "{ not json }", 60);
        let first = load_settings_snapshot(&agent, &agent, &agent, false);
        let fresh = SettingsManager::create(&agent, &agent, &agent, false);
        assert!(first.global_settings_load_error().is_some());
        assert_eq!(
            first.global_settings_load_error(),
            fresh.global_settings_load_error()
        );
        assert_eq!(
            first.project_settings_load_error(),
            fresh.project_settings_load_error()
        );
        assert_eq!(first.get(), fresh.get());
        let second = load_settings_snapshot(&agent, &agent, &agent, false);
        assert!(!Arc::ptr_eq(&first, &second));
    }

    #[test]
    fn a_load_of_a_just_written_file_is_not_kept() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let agent = tmp.path().to_string_lossy().into_owned();
        std::fs::write(tmp.path().join("settings.json"), r#"{"a":1}"#).expect("write");
        let first = load_settings_snapshot(&agent, &agent, &agent, false);
        let second = load_settings_snapshot(&agent, &agent, &agent, false);
        assert!(!Arc::ptr_eq(&first, &second));
        assert_eq!(first.get(), second.get());
    }
}
