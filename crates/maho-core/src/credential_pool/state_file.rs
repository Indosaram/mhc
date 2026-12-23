//! Port of senpi packages/coding-agent/src/core/credential-pool/state-file.ts.
//!
//! The pool state file's lock, lock-free read, and atomic replace. Lock acquisition is the workspace
//! lockfile policy (`acquire_lock_async`), which already queues and retries within the budget.

use std::path::Path;
use std::time::Instant;

use maho_support::{is_sharing_violation, replace_file};

use crate::lockfile_policy::{CredentialStoreBusyError, LockGuard, acquire_lock_async};

/// Waits for the file lock within `budget_ms`, then fails naming the lock and the wait.
pub async fn acquire_state_file_lock(
    path: &str,
    budget_ms: u64,
) -> Result<LockGuard, CredentialStoreBusyError> {
    acquire_lock_async(path, budget_ms).await
}

/// The file's content, or `None` when it does not exist yet.
pub fn read_state_file(path: &str) -> std::io::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[derive(Debug)]
pub enum StateFileWriteError {
    Io(std::io::Error),
    /// A transient refusal outlasted the retries; reads as a busy store.
    Busy(CredentialStoreBusyError),
}

impl std::fmt::Display for StateFileWriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => std::fmt::Display::fmt(error, f),
            Self::Busy(error) => f.write_str(&error.message()),
        }
    }
}

impl std::error::Error for StateFileWriteError {}

/// Stages the document beside the file and renames it over the target, so a reader that takes no lock
/// always sees one complete document. New files are owner-only (0o600); an existing file keeps its
/// mode, and a symlink stays a link. A replace that Windows refuses transiently (antivirus, the
/// indexer, a lock-free reader) is retried; a refusal that outlasts the retries reads as a busy store.
pub async fn write_state_file_atomic(path: &str, content: &str) -> Result<(), StateFileWriteError> {
    let started = Instant::now();
    let target = path.to_owned();
    let content = content.to_owned();
    tokio::task::spawn_blocking(move || {
        let target = Path::new(&target);
        let mode = (!target.exists()).then_some(0o600);
        replace_file(target, content.as_bytes(), mode)
    })
    .await
    .unwrap_or_else(|error| Err(std::io::Error::other(error)))
    .map_err(|error| {
        if is_sharing_violation(&error) {
            let waited = started.elapsed().as_millis() as u64;
            StateFileWriteError::Busy(CredentialStoreBusyError::new(
                format!("{path}: {error}"),
                waited,
            ))
        } else {
            StateFileWriteError::Io(error)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_missing_file_as_absent() {
        let dir = tempfile::tempdir().ok();
        let path = dir
            .as_ref()
            .map(|dir| dir.path().join("missing.json"))
            .unwrap_or_default();
        assert!(matches!(read_state_file(&path.to_string_lossy()), Ok(None)));
    }

    #[tokio::test]
    async fn replaces_the_file_atomically_and_leaves_no_temp_behind() {
        let Some(dir) = tempfile::tempdir().ok() else {
            panic!("tempdir")
        };
        let path = dir.path().join("state.json").to_string_lossy().into_owned();
        assert!(write_state_file_atomic(&path, "{\"a\":1}").await.is_ok());
        assert!(write_state_file_atomic(&path, "{\"a\":2}").await.is_ok());
        assert_eq!(
            read_state_file(&path).ok().flatten().as_deref(),
            Some("{\"a\":2}")
        );
        let leftovers = std::fs::read_dir(dir.path())
            .map(|entries| entries.count())
            .unwrap_or(0);
        assert_eq!(leftovers, 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path)
                .map(|m| m.permissions().mode() & 0o777)
                .unwrap_or(0);
            assert_eq!(mode, 0o600);
        }
    }
}
