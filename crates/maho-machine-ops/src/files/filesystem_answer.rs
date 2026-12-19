//! Port of `packages/machine-ops/src/files/filesystem-answer.ts` (`senpi#6736`, landed in `senpi#8768`).

use crate::errors::{MachineOpError, OpErrorCode};
use crate::types::AbortSignal;
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long a filesystem lookup (open, stat, access, readdir, mkdir) may go unanswered before its call fails.
pub const FILESYSTEM_ANSWER_DEADLINE_MS: u64 = 5000;

/// A lookup the filesystem did not answer within `deadline_ms`; the call was abandoned. It converts into an
/// `io_error` [`MachineOpError`] that [`MachineOpError::is_filesystem_not_answering`] recognises.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilesystemNotAnsweringError {
    pub path: PathBuf,
    pub deadline_ms: u64,
}

impl fmt::Display for FilesystemNotAnsweringError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: the filesystem did not answer within {} s, so the call was abandoned (the OS holds lookups in a privacy-protected folder awaiting access approval, or on a stalled mount)",
            self.path.display(),
            self.deadline_ms as f64 / 1000.0,
        )
    }
}

impl std::error::Error for FilesystemNotAnsweringError {}

impl From<FilesystemNotAnsweringError> for MachineOpError {
    fn from(error: FilesystemNotAnsweringError) -> Self {
        Self {
            code: OpErrorCode::IoError,
            message: error.to_string(),
            fs_code: None,
            unanswered_path: Some(error.path),
        }
    }
}

fn aborted() -> MachineOpError {
    MachineOpError::new(OpErrorCode::Aborted, "Operation aborted")
}

/// Settle with `lookup`, or fail once `signal` aborts or the filesystem has not answered within the default
/// [`FILESYSTEM_ANSWER_DEADLINE_MS`]. See [`filesystem_answer_ms`].
pub async fn filesystem_answer<T>(
    lookup: impl Future<Output = std::io::Result<T>>,
    syscall: &str,
    path: &Path,
    signal: Option<&AbortSignal>,
) -> Result<T, MachineOpError> {
    filesystem_answer_ms(lookup, syscall, path, signal, FILESYSTEM_ANSWER_DEADLINE_MS).await
}

/// Settle with `lookup`, or fail once `signal` aborts or the filesystem has not answered within `deadline_ms`
/// (senpi#6736). The OS can hold a lookup instead of answering it: a macOS privacy prompt nobody answers, a stalled
/// network mount. Such a call keeps its blocking-pool thread until the OS answers and cannot be cancelled, so the
/// caller is released and the lookup is dropped with its handler detached; an answer that arrives after that, a file
/// handle included, is dropped (closed) with it. A lookup that fails keeps its errno, labelled with `syscall` and
/// `path` the way Node's `fs` reports it.
pub async fn filesystem_answer_ms<T>(
    lookup: impl Future<Output = std::io::Result<T>>,
    syscall: &str,
    path: &Path,
    signal: Option<&AbortSignal>,
    deadline_ms: u64,
) -> Result<T, MachineOpError> {
    if signal.is_some_and(AbortSignal::is_aborted) {
        return Err(aborted());
    }
    let cancelled = async {
        match signal {
            Some(signal) => signal.cancelled().await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::select! {
        answer = tokio::time::timeout(Duration::from_millis(deadline_ms), lookup) => match answer {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => Err(MachineOpError::from_io(&error, Some(syscall), Some(path))),
            Err(_elapsed) => Err(FilesystemNotAnsweringError {
                path: path.to_path_buf(),
                deadline_ms,
            }
            .into()),
        },
        () = cancelled => Err(aborted()),
    }
}

/// `open`, bounded by [`filesystem_answer`]; a handle the filesystem hands over after the call gave up is closed.
pub async fn open_answered(
    path: &Path,
    options: &tokio::fs::OpenOptions,
    signal: Option<&AbortSignal>,
) -> Result<tokio::fs::File, MachineOpError> {
    open_answered_ms(path, options, signal, FILESYSTEM_ANSWER_DEADLINE_MS).await
}

/// [`open_answered`] with an explicit answer deadline.
pub async fn open_answered_ms(
    path: &Path,
    options: &tokio::fs::OpenOptions,
    signal: Option<&AbortSignal>,
    deadline_ms: u64,
) -> Result<tokio::fs::File, MachineOpError> {
    filesystem_answer_ms(options.open(path), "open", path, signal, deadline_ms).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A call that must settle gets an outer bound, so a regression fails its test instead of hanging it.
    const SETTLE_BOUND: Duration = Duration::from_secs(10);

    async fn settles<T>(call: impl Future<Output = T>) -> T {
        tokio::time::timeout(SETTLE_BOUND, call)
            .await
            .expect("the call settled within its bound")
    }

    #[tokio::test]
    async fn a_lookup_the_filesystem_never_answers_fails_naming_the_path() {
        // Given: a lookup that never completes, the stand-in for a stalled mount
        let path = Path::new("/mnt/held/report.png");
        let lookup = std::future::pending::<std::io::Result<()>>();
        // When
        let error = settles(filesystem_answer_ms(lookup, "stat", path, None, 20))
            .await
            .expect_err("an unanswered lookup fails the call");
        // Then
        assert!(error.is_filesystem_not_answering());
        assert_eq!(error.code, OpErrorCode::IoError);
        assert_eq!(error.unanswered_path.as_deref(), Some(path));
        assert_eq!(
            error.message,
            "/mnt/held/report.png: the filesystem did not answer within 0.02 s, so the call was abandoned (the OS holds lookups in a privacy-protected folder awaiting access approval, or on a stalled mount)"
        );
    }

    #[test]
    fn the_default_deadline_reads_as_whole_seconds() {
        let message = FilesystemNotAnsweringError {
            path: PathBuf::from("/Users/me/Library/Mail"),
            deadline_ms: FILESYSTEM_ANSWER_DEADLINE_MS,
        }
        .to_string();
        assert!(message.contains("did not answer within 5 s,"), "{message}");
    }

    #[tokio::test]
    async fn an_answered_lookup_passes_through() {
        let answered = async { Ok::<_, std::io::Error>(7) };
        let value = settles(filesystem_answer_ms(
            answered,
            "stat",
            Path::new("/p"),
            None,
            20,
        ))
        .await
        .expect("the lookup was answered");
        assert_eq!(value, 7);
    }

    #[tokio::test]
    async fn a_lookup_the_filesystem_refuses_keeps_its_errno_and_is_not_a_stall() {
        let refused = async { Err::<(), _>(std::io::Error::from(std::io::ErrorKind::NotFound)) };
        let error = settles(filesystem_answer_ms(
            refused,
            "stat",
            Path::new("/gone"),
            None,
            20,
        ))
        .await
        .expect_err("a missing path fails");
        assert!(!error.is_filesystem_not_answering());
        assert_eq!(error.code, OpErrorCode::NotFound);
        assert_eq!(error.fs_code.as_deref(), Some("ENOENT"));
        assert!(error.message.ends_with("stat '/gone'"), "{}", error.message);
    }

    #[tokio::test]
    async fn an_abort_releases_the_caller_before_the_deadline() {
        // Given: a lookup that never answers under a deadline far beyond the test's bound
        let signal = AbortSignal::default();
        let lookup = filesystem_answer_ms(
            std::future::pending::<std::io::Result<()>>(),
            "open",
            Path::new("/p"),
            Some(&signal),
            600_000,
        );
        // When: the call aborts while the lookup is in flight
        let (outcome, ()) = tokio::join!(settles(lookup), async { signal.abort() });
        // Then
        let error = outcome.expect_err("an aborted call fails");
        assert_eq!(error.code, OpErrorCode::Aborted);
        assert!(!error.is_filesystem_not_answering());
    }

    #[tokio::test]
    async fn an_aborted_call_never_starts_its_lookup() {
        let signal = AbortSignal::default();
        signal.abort();
        let started = AtomicBool::new(false);
        let lookup = async {
            started.store(true, Ordering::SeqCst);
            Ok::<_, std::io::Error>(())
        };
        let error = settles(filesystem_answer_ms(
            lookup,
            "open",
            Path::new("/p"),
            Some(&signal),
            20,
        ))
        .await
        .expect_err("an aborted call fails");
        assert_eq!(error.code, OpErrorCode::Aborted);
        assert!(!started.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn an_answer_that_arrives_after_the_deadline_is_discarded() {
        // Given: a lookup answered only through a channel nobody feeds before the deadline
        let (answer, answered) = tokio::sync::oneshot::channel::<std::io::Result<u32>>();
        let lookup = async {
            answered
                .await
                .unwrap_or_else(|_| Err(std::io::Error::other("dropped")))
        };
        // When
        let error = settles(filesystem_answer_ms(
            lookup,
            "open",
            Path::new("/p"),
            None,
            20,
        ))
        .await
        .expect_err("the lookup stalled");
        // Then: the abandoned lookup is gone with its receiver, so a late answer has nowhere to land
        assert!(error.is_filesystem_not_answering());
        assert!(answer.send(Ok(1)).is_err());
    }
}
