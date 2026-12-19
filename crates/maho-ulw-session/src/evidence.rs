//! Age-based retention for the project's `.omo/evidence/` (omo #10799).
//!
//! QA artifacts (screenshots, logs, transcripts) land under `<project>/.omo/evidence/` and can grow
//! to gigabytes. At session start every folder there whose newest entry is older than
//! `evidence.retention_days` (default 30; `0` keeps everything) is deleted. `ulw/` holds one folder
//! per ulw-loop session, so each of those ages on its own.
//!
//! Symlinks are never followed: a linked `.omo` or `.omo/evidence` stops the sweep, and a link
//! inside the tree counts only by its own timestamp and is removed as a link, never through it. The
//! home directory, and any directory that contains it, is never a project: there `.omo` is the omo
//! home (or no project's), so nothing is swept.

use maho_config::{DiagnosticKind, LoadResult};
use maho_ext_api::{ComponentLogger, EventKind, EventResult, ExtensionApi, ExtensionHandler};
use serde_json::json;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

/// Retention when `evidence.retention_days` is not set.
pub const DEFAULT_RETENTION_DAYS: u64 = 30;
const EVIDENCE_PATH: [&str; 2] = [".omo", "evidence"];
/// ulw-loop writes every session under one shared folder, so each session folder ages on its own.
const SESSION_GROUPS: [&str; 1] = ["ulw"];
const DAY_SECS: u64 = 86_400;

/// What one sweep removed and what it could not remove, as `.omo/evidence/...` display paths.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SweepResult {
    pub removed: Vec<String>,
    pub failed: Vec<SweepFailure>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct SweepFailure {
    pub path: String,
    pub message: String,
}

/// Deletes the evidence folders under `repo_root` whose newest entry is older than
/// `retention_days` before `now`. `home_dirs` are the user's home directories (see
/// [`default_home_dirs`]); a `repo_root` that is one of them, or contains one, is never swept.
pub fn sweep_expired_evidence(
    repo_root: &Path,
    retention_days: u64,
    now: SystemTime,
    home_dirs: &[PathBuf],
) -> SweepResult {
    let mut result = SweepResult::default();
    if retention_days == 0 || contains_home_dir(repo_root, home_dirs) {
        return result;
    }
    let Some(cutoff) =
        now.checked_sub(Duration::from_secs(DAY_SECS.saturating_mul(retention_days)))
    else {
        return result;
    };
    let workspace = repo_root.join(EVIDENCE_PATH[0]);
    let root = workspace.join(EVIDENCE_PATH[1]);
    let folders = match evidence_units(&workspace, &root) {
        Ok(folders) => folders,
        Err(error) => {
            result.failed.push(SweepFailure {
                path: EVIDENCE_PATH.join("/"),
                message: error.to_string(),
            });
            return result;
        }
    };
    for folder in folders {
        let display = display_path(&folder);
        let path = folder
            .iter()
            .fold(root.clone(), |path, name| path.join(name));
        match newest_timestamp(&path) {
            Ok(newest) if newest >= cutoff => continue,
            Ok(_) => {}
            // Another session sweeping the same project removed it (or part of it) meanwhile.
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                result.failed.push(SweepFailure {
                    path: display,
                    message: error.to_string(),
                });
                continue;
            }
        }
        match fs::remove_dir_all(&path) {
            Ok(()) => result.removed.push(display),
            // Another session sweeping the same project got there first.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => result.failed.push(SweepFailure {
                path: display,
                message: error.to_string(),
            }),
        }
    }
    result
}

/// `HOME`, `USERPROFILE` and the operating-system account home.
pub fn default_home_dirs() -> Vec<PathBuf> {
    ["HOME", "USERPROFILE"]
        .into_iter()
        .filter_map(std::env::var_os)
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .chain(maho_config::account_home())
        .collect()
}

/// `evidence.retention_days` from one config load. The sweep deletes files, so a load that dropped
/// a file or a value is an error naming the failures instead of a fall back to the default; only
/// an absent setting gets [`DEFAULT_RETENTION_DAYS`].
pub fn retention_days(loaded: &LoadResult) -> Result<u64, String> {
    let failures: Vec<&str> = loaded
        .diagnostics
        .iter()
        .filter(|diagnostic| {
            matches!(
                diagnostic.kind,
                DiagnosticKind::InvalidValue
                    | DiagnosticKind::Parse
                    | DiagnosticKind::Profile
                    | DiagnosticKind::Read
                    | DiagnosticKind::Validation
            )
        })
        .map(|diagnostic| diagnostic.message.as_str())
        .collect();
    if !failures.is_empty() {
        return Err(failures.join("; "));
    }
    Ok(loaded.view["evidence"]["retention_days"]
        .as_u64()
        .unwrap_or(DEFAULT_RETENTION_DAYS))
}

/// Sweeps the session's project once per session start, off the event loop: the session never
/// waits for it.
pub(crate) fn register(api: &mut ExtensionApi) {
    let on_start: ExtensionHandler = Arc::new(move |_event, ctx| {
        let cwd = ctx.cwd.clone();
        let logger = ctx.logger.clone();
        Box::pin(async move {
            drop(tokio::task::spawn_blocking(move || {
                sweep_project(&cwd, logger.as_deref());
            }));
            Ok(EventResult::None)
        })
    });
    api.on(EventKind::SessionStart, on_start);
}

fn sweep_project(cwd: &Path, logger: Option<&dyn ComponentLogger>) {
    let loaded = maho_config::load_native_cached(cwd, &maho_config::process_env());
    let days = match retention_days(&loaded) {
        Ok(days) => days,
        Err(error) => {
            warn(
                logger,
                &format!("evidence retention skipped: configuration unreadable: {error}"),
            );
            return;
        }
    };
    let result = sweep_expired_evidence(cwd, days, SystemTime::now(), &default_home_dirs());
    if !result.removed.is_empty()
        && let Some(logger) = logger
    {
        logger.info(
            "evidence retention removed expired folders",
            Some(&json!({"retentionDays": days, "removed": result.removed})),
        );
    }
    for failure in &result.failed {
        warn(
            logger,
            &format!(
                "evidence retention could not remove {}: {}",
                failure.path, failure.message
            ),
        );
    }
}

fn warn(logger: Option<&dyn ComponentLogger>, message: &str) {
    match logger {
        Some(logger) => logger.warn(message, None),
        None => maho_ext_api::diagnostic(message),
    }
}

fn display_path(folder: &[OsString]) -> String {
    EVIDENCE_PATH
        .iter()
        .map(|name| (*name).to_owned())
        .chain(
            folder
                .iter()
                .map(|name| name.to_string_lossy().into_owned()),
        )
        .collect::<Vec<_>>()
        .join("/")
}

/// Compared both as given and as real paths, since the cwd and `HOME` can disagree in symlink form
/// (`/var` vs `/private/var`).
fn contains_home_dir(repo_root: &Path, home_dirs: &[PathBuf]) -> bool {
    let roots = path_forms(repo_root);
    home_dirs.iter().any(|home| {
        path_forms(home)
            .iter()
            .any(|home| roots.iter().any(|root| home.starts_with(root)))
    })
}

fn path_forms(path: &Path) -> Vec<PathBuf> {
    let given = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    match fs::canonicalize(&given) {
        Ok(real) => vec![given, real],
        Err(_) => vec![given],
    }
}

fn evidence_units(workspace: &Path, root: &Path) -> io::Result<Vec<Vec<OsString>>> {
    if !is_real_directory(workspace)? || !is_real_directory(root)? {
        return Ok(Vec::new());
    }
    retention_units(root)
}

fn retention_units(root: &Path) -> io::Result<Vec<Vec<OsString>>> {
    let mut units = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name();
        if !name
            .to_str()
            .is_some_and(|name| SESSION_GROUPS.contains(&name))
        {
            units.push(vec![name]);
            continue;
        }
        for session in fs::read_dir(entry.path())? {
            let session = session?;
            if session.file_type()?.is_dir() {
                units.push(vec![name.clone(), session.file_name()]);
            }
        }
    }
    Ok(units)
}

/// The newest modification time in the tree at `path`, the directories themselves included. A
/// symlink counts by its own timestamp and is never entered.
fn newest_timestamp(path: &Path) -> io::Result<SystemTime> {
    let mut newest = fs::symlink_metadata(path)?.modified()?;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let child = entry.path();
        let stamp = if entry.file_type()?.is_dir() {
            newest_timestamp(&child)?
        } else {
            fs::symlink_metadata(&child)?.modified()?
        };
        newest = newest.max(stamp);
    }
    Ok(newest)
}

fn is_real_directory(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(meta.is_dir()),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}
