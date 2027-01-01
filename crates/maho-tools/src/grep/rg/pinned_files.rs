//! Port of `packages/coding-agent/src/core/tools/grep/rg/pinned-files.ts` (senpi#7528): rg reads content only from a
//! descriptor the identity guard has opened and checked, never from a name it could reopen as another object.

use super::{
    enumerate::Candidate,
    json_rows::{SegmentRows, collect_segment_rows},
    process::{check, run, until_stopped},
};
use crate::{
    definition::AbortSignal,
    grep::{engine::*, roots::IdentityGuard},
};
use std::{fs::File, io, path::Path, sync::Arc, time::Instant};

/// Pinned files held open at once; a launch carries at most this many.
const FD_BATCH: usize = 200;

fn is_refusal(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|source| source.is::<maho_grep::IdentityRefused>())
}

/// Runs `work` on the blocking pool. The pool cannot be cancelled: a stalled mount holds its thread, not the search.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
    deadline: Instant,
    signal: &AbortSignal,
) -> Result<T, GrepEngineError> {
    until_stopped(
        async {
            tokio::task::spawn_blocking(work)
                .await
                .map_err(|error| GrepEngineError::EngineUnavailable(error.to_string()))
        },
        deadline,
        signal,
    )
    .await
}

/// Opens `candidate` through the identity guard and hands the descriptor to `read`, on the blocking pool. `None` when
/// that descriptor is a protected identity file: the candidate is skipped unread and reported.
async fn through_descriptor<T: Send + 'static>(
    guard: &Arc<IdentityGuard>,
    candidate: &Candidate,
    result: &mut GrepEngineResult,
    deadline: Instant,
    signal: &AbortSignal,
    read: impl FnOnce(File) -> io::Result<T> + Send + 'static,
) -> Result<Option<T>, GrepEngineError> {
    let (guard, path) = (Arc::clone(guard), candidate.absolute.clone());
    let outcome = blocking(move || read(guard.open(&path)?), deadline, signal).await?;
    match outcome {
        Ok(value) => Ok(Some(value)),
        // SAFETY-DIVERGENCE(packages/coding-agent/src/core/tools/grep/rg/pinned-files.ts): upstream's `openToolFile`
        // refusal fails the whole search; here the candidate is skipped unread and reported, as native grep does
        // (docs/divergences.md, IDENTITY-ALIAS-SKIP).
        Err(error) if is_refusal(&error) => {
            result.warnings.push(maho_grep::GrepWarning {
                path: Some(candidate.display.clone()),
                code: "IO_ERROR".into(),
                message: error.to_string(),
            });
            Ok(None)
        }
        Err(error) => {
            // A read the search's own deadline or abort cut short reports that, not the interruption.
            check(deadline, signal)?;
            Err(GrepEngineError::EngineUnavailable(format!(
                "{}: {error}",
                candidate.absolute.display()
            )))
        }
    }
}

/// Whether the candidate holds a NUL anywhere, including past rg's first search buffer, read through a descriptor
/// the identity guard authorized. `None` when that descriptor is a protected identity file (see `through_descriptor`).
pub(crate) async fn contains_nul(
    guard: &Arc<IdentityGuard>,
    candidate: &Candidate,
    result: &mut GrepEngineResult,
    deadline: Instant,
    signal: &AbortSignal,
) -> Result<Option<bool>, GrepEngineError> {
    let stop = signal.clone();
    through_descriptor(
        guard,
        candidate,
        result,
        deadline,
        signal,
        move |mut file| {
            maho_grep::contains_nul(&mut file, || {
                check(deadline, &stop).map_err(|_| io::ErrorKind::Interrupted.into())
            })
        },
    )
    .await
}

/// Searches `candidates` with rg, each through a descriptor the identity guard opened and checked once: passing rg the
/// original names would let it reopen a different object after admission. `flags` is the fixed part of the argument
/// list and the rows land in `rows`. A candidate whose descriptor is an identity file is skipped unread; the result
/// says whether any rg launch ran.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn match_pinned_files<'a>(
    candidates: &[&'a Candidate],
    guard: &Arc<IdentityGuard>,
    flags: &[String],
    cwd: &Path,
    request: &GrepEngineRequest,
    rows: &mut SegmentRows<'a>,
    result: &mut GrepEngineResult,
    deadline: Instant,
    signal: &AbortSignal,
) -> Result<bool, GrepEngineError> {
    let mut launched = false;
    for batch in candidates.chunks(FD_BATCH) {
        let mut files = Vec::with_capacity(batch.len());
        for &candidate in batch {
            if let Some(file) =
                through_descriptor(guard, candidate, result, deadline, signal, Ok).await?
            {
                files.push((candidate, file));
            }
        }
        // rg named no file would search its stdin or walk its cwd, neither of them a pinned file.
        if files.is_empty() {
            continue;
        }
        launched = true;
        search_batch(files, flags, cwd, request, rows, deadline, signal).await?;
    }
    Ok(launched)
}

/// One launch over the files, rg inheriting each at the descriptor number it has here and naming it `/dev/fd/<number>`.
#[cfg(unix)]
async fn search_batch<'a>(
    files: Vec<(&'a Candidate, File)>,
    flags: &[String],
    cwd: &Path,
    request: &GrepEngineRequest,
    rows: &mut SegmentRows<'a>,
    deadline: Instant,
    signal: &AbortSignal,
) -> Result<(), GrepEngineError> {
    use std::{collections::HashMap, os::fd::AsRawFd};
    let names: Vec<String> = files
        .iter()
        .map(|(_, file)| format!("/dev/fd/{}", file.as_raw_fd()))
        .collect();
    let mut args = flags.to_vec();
    args.extend(names.iter().cloned());
    let descriptors: Vec<&File> = files.iter().map(|(_, file)| file).collect();
    let output = run(&args, cwd, None, &descriptors, deadline, signal).await?;
    let candidates: HashMap<&str, &Candidate> = names
        .iter()
        .map(String::as_str)
        .zip(files.iter().map(|(candidate, _)| *candidate))
        .collect();
    collect_segment_rows(rows, &output, request, |name| candidates.get(name).copied())
}

/// One launch per file, its content on rg's stdin: Windows has no `/dev/fd`. Launches run side by side, since a
/// process start is slow there, and their rows are collected in candidate order. The one file's rows carry rg's `<stdin>`
/// for a path, which names no other candidate.
#[cfg(windows)]
async fn search_batch<'a>(
    files: Vec<(&'a Candidate, File)>,
    flags: &[String],
    cwd: &Path,
    request: &GrepEngineRequest,
    rows: &mut SegmentRows<'a>,
    deadline: Instant,
    signal: &AbortSignal,
) -> Result<(), GrepEngineError> {
    use futures::{StreamExt, TryStreamExt, future::BoxFuture};
    use std::io::Read;
    type Search<'s, 'a> = BoxFuture<'s, Result<(&'a Candidate, Vec<u8>), GrepEngineError>>;
    let launches = std::thread::available_parallelism().map_or(1, usize::from);
    let mut searches: Vec<Search<'_, 'a>> = Vec::with_capacity(files.len());
    for (candidate, mut file) in files {
        searches.push(Box::pin(async move {
            let content = blocking(
                move || {
                    let mut content = Vec::new();
                    file.read_to_end(&mut content).map(|_| content)
                },
                deadline,
                signal,
            )
            .await?
            .map_err(|error| {
                GrepEngineError::EngineUnavailable(format!(
                    "{}: {error}",
                    candidate.absolute.display()
                ))
            })?;
            let output = run(flags, cwd, Some(content), &[], deadline, signal).await?;
            Ok((candidate, output))
        }));
    }
    let mut outputs = futures::stream::iter(searches).buffered(launches);
    while let Some((candidate, output)) = outputs.try_next().await? {
        collect_segment_rows(rows, &output, request, |_| Some(candidate))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grep::rg::enumerate::Root;
    use maho_machine_ops::with_device_identity_directory;
    use std::time::Duration;

    fn candidate(path: &Path, display: &str) -> Candidate {
        let cwd = path.parent().expect("parent").to_path_buf();
        Candidate {
            absolute: path.to_path_buf(),
            canonical: path.to_path_buf(),
            display: display.into(),
            root: Arc::new(Root {
                path: cwd.clone(),
                alias: cwd.clone(),
                cwd,
                file: false,
            }),
            size: 0,
            ordinal: 1,
            binary: false,
        }
    }

    fn empty_result() -> GrepEngineResult {
        GrepEngineResult {
            matches: Vec::new(),
            file_counts: Vec::new(),
            counts: maho_grep::GrepCounts {
                matches: Some(0),
                files: 0,
                exact: true,
            },
            files_searched: 0,
            files_total: None,
            resume_after: None,
            limit_reached: false,
            per_file_limit_reached: false,
            skipped_binary: 0,
            missing_paths: Vec::new(),
            warnings: Vec::new(),
            timed_out: false,
            elapsed_ms: 0.0,
            effective_pattern: String::new(),
            pattern_kind: "regex".into(),
            regex_engine: "rust".into(),
        }
    }

    #[tokio::test]
    async fn a_candidate_that_is_an_identity_when_opened_is_skipped_unread_and_reported() {
        // Given: a device identity, a hard link to it that enumeration took for an ordinary file, and an ordinary file
        let directory = tempfile::tempdir().expect("tempdir");
        let root = dunce::canonicalize(directory.path()).expect("canonicalize");
        let service = root.join("svc");
        std::fs::create_dir(&service).expect("mkdir svc");
        let identity = service.join("device-identity.json");
        std::fs::write(&identity, "needle in the identity\n").expect("write identity");
        let alias_path = root.join("alias.txt");
        std::fs::hard_link(&identity, &alias_path).expect("hard link");
        let plain_path = root.join("plain.txt");
        std::fs::write(&plain_path, "needle in a normal file\n").expect("write plain");
        let alias = candidate(&alias_path, "alias.txt");
        let plain = candidate(&plain_path, "plain.txt");
        let deadline = Instant::now() + Duration::from_secs(30);
        let signal = AbortSignal::default();
        let mut result = empty_result();

        with_device_identity_directory(Some(service), async {
            let guard = Arc::new(IdentityGuard::load().await.expect("identity guard"));

            // When: each is opened for the binary scan, and the alias alone is opened for the search
            let ordinary = contains_nul(&guard, &plain, &mut result, deadline, &signal).await;
            let refused = contains_nul(&guard, &alias, &mut result, deadline, &signal).await;
            let mut rows = SegmentRows::default();
            let launched = match_pinned_files(
                &[&alias],
                &guard,
                &[],
                &root,
                &GrepEngineRequest::default(),
                &mut rows,
                &mut result,
                deadline,
                &signal,
            )
            .await;

            // Then: the ordinary file is scanned, the alias is skipped unread both times and reported, and nothing
            // that no file supplied reaches rg
            assert_eq!(ordinary.expect("the ordinary file is scanned"), Some(false));
            assert_eq!(refused.expect("an identity alias is not an error"), None);
            assert!(!launched.expect("an identity alias is not an error"));
            assert!(rows.files.is_empty());
        })
        .await;
        let warned: Vec<_> = result
            .warnings
            .iter()
            .map(|warning| (warning.path.as_deref(), warning.code.as_str()))
            .collect();
        assert_eq!(warned, [(Some("alias.txt"), "IO_ERROR"); 2]);
        for warning in &result.warnings {
            assert!(
                warning.message.starts_with("IDENTITY_FILE_REFUSED")
                    && warning.message.ends_with("device-identity.json"),
                "{}",
                warning.message
            );
        }
    }
}
