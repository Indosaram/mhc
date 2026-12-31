use super::sink::{build_searcher, search_reader};
use crate::cancel::{CancelToken, Checkpoint};
use crate::identity::Identities;
use crate::walk::Candidate;
use crate::{GrepMatch, GrepOptions, GrepWarning};
use grep_regex::RegexMatcher;
use grep_searcher::Searcher;
use std::fs::File;
use std::io::{self, Read};

const READ_CHUNK: usize = 64 * 1024;

#[derive(Default)]
pub(super) struct FileResult {
    pub(super) rows: Vec<GrepMatch>,
    pub(super) matching: u32,
    pub(super) per_file_limit: bool,
    pub(super) binary: bool,
    pub(super) warning: Option<Box<GrepWarning>>,
}

/// Per-worker reusable search state so each rayon worker allocates one
/// `Searcher` line buffer (and, lazily, one NUL tail-scan buffer) instead of
/// allocating 128 KiB per file.
pub(super) struct WorkerState {
    searcher: Searcher,
    nul_buf: Vec<u8>,
}

impl WorkerState {
    pub(super) fn new(options: &GrepOptions) -> Self {
        Self {
            searcher: build_searcher(options),
            nul_buf: Vec::new(),
        }
    }
}

/// Reads the whole file once through a fixed buffer. A NUL anywhere makes the
/// file binary, even past the point a capped search would stop reading. `check`
/// runs before every read, so a caller can stop a long scan.
pub fn contains_nul(file: &mut File, mut check: impl FnMut() -> io::Result<()>) -> io::Result<bool> {
    let mut buffer = vec![0_u8; READ_CHUNK];
    loop {
        check()?;
        let n = file.read(&mut buffer)?;
        if n == 0 {
            return Ok(false);
        }
        if memchr::memchr(0, &buffer[..n]).is_some() {
            return Ok(true);
        }
    }
}

struct NulCheckingReader<'a, R> {
    inner: R,
    cancel: &'a CancelToken,
    saw_nul: bool,
    eof: bool,
    cancel_err: Option<io::Error>,
}

impl<R: Read> Read for NulCheckingReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Err(err) = self.cancel.check(Checkpoint::Read) {
            self.cancel_err = Some(err);
            // Use ErrorKind::Other rather than Interrupted so grep-searcher
            // does not retry a cancelled read.
            return Err(io::Error::other("search cancelled"));
        }
        let n = self.inner.read(buf)?;
        if n == 0 {
            self.eof = true;
            return Ok(0);
        }
        #[cfg(test)]
        crate::test_stats::READ_BYTES.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
        if memchr::memchr(0, &buf[..n]).is_some() {
            self.saw_nul = true;
            return Err(io::Error::other("binary file"));
        }
        Ok(n)
    }
}

fn search_file(
    candidate: &Candidate,
    options: &GrepOptions,
    regex: &RegexMatcher,
    cancel: &CancelToken,
    identities: &Identities,
    worker: &mut WorkerState,
) -> io::Result<FileResult> {
    cancel.check(Checkpoint::BeforeRead)?;
    // The descriptor is what gets read, so it is what is checked: a candidate swapped for a hard link to an identity
    // after the walk is refused here, whatever its name (senpi#7528). The caller skips it with a warning.
    let file = identities.open(&candidate.path)?;
    let mut reader = NulCheckingReader {
        inner: file,
        cancel,
        saw_nul: false,
        eof: false,
        cancel_err: None,
    };
    let search_outcome = search_reader(
        &mut worker.searcher,
        candidate,
        options,
        regex,
        cancel,
        &mut reader,
    );
    if let Some(err) = reader.cancel_err.take() {
        return Err(err);
    }
    // A late NUL must discard earlier matches in every output mode.
    if reader.saw_nul {
        return Ok(FileResult {
            binary: true,
            ..FileResult::default()
        });
    }
    let file_result = search_outcome?;
    // If search_reader stopped early (e.g. Files mode or per-file/global cap),
    // finish scanning the remaining tail from the current offset so a NUL past
    // the stop point still marks the whole file binary and discards matches.
    if !reader.eof {
        if worker.nul_buf.is_empty() {
            worker.nul_buf.resize(READ_CHUNK, 0);
        }
        loop {
            cancel.check(Checkpoint::Read)?;
            let n = reader.inner.read(&mut worker.nul_buf)?;
            if n == 0 {
                break;
            }
            #[cfg(test)]
            crate::test_stats::READ_BYTES.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
            if memchr::memchr(0, &worker.nul_buf[..n]).is_some() {
                return Ok(FileResult {
                    binary: true,
                    ..FileResult::default()
                });
            }
        }
    }
    cancel.check(Checkpoint::Finish)?;
    Ok(file_result)
}

pub(super) fn search_one(
    candidate: &Candidate,
    options: &GrepOptions,
    regex: &RegexMatcher,
    cancel: &CancelToken,
    identities: &Identities,
    worker: &mut WorkerState,
) -> io::Result<FileResult> {
    match search_file(candidate, options, regex, cancel, identities, worker) {
        Ok(result) => Ok(result),
        Err(error) if cancel.is_aborted() || cancel.timed_out() => Err(error),
        // SAFETY-DIVERGENCE(crates/senpi-grep/src/search/read.rs): upstream returns `PermissionDenied`, the
        // refusal of an identity file, which fails the whole search; here the file is skipped with a warning
        // (docs/divergences.md, IDENTITY-ALIAS-SKIP).
        Err(error) => Ok(FileResult {
            warning: Some(Box::new(GrepWarning {
                path: Some(candidate.display.clone()),
                code: "IO_ERROR".into(),
                message: error.to_string(),
            })),
            ..FileResult::default()
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::matcher;
    use std::path::Path;

    fn candidate(path: &Path) -> Candidate {
        Candidate {
            path: path.to_path_buf(),
            display: "candidate".into(),
        }
    }

    #[test]
    fn a_candidate_that_is_an_identity_when_opened_is_skipped_unread() {
        // Given: the walk saw alias.txt as an ordinary file; opened now, it is a hard link to the identity
        let dir = tempfile::tempdir().unwrap();
        let identity = dir.path().join("device-identity.json");
        std::fs::write(&identity, "needle in the identity\n").unwrap();
        let alias = dir.path().join("alias.txt");
        std::fs::hard_link(&identity, &alias).unwrap();
        let plain = dir.path().join("plain.txt");
        std::fs::write(&plain, "needle in a normal file\n").unwrap();
        let identities = Identities::new(&[identity.to_str().unwrap().to_owned()]);
        let options = GrepOptions {
            pattern: "needle".into(),
            ..GrepOptions::default()
        };
        let regex = matcher::compile(&options).unwrap();
        let cancel = CancelToken::new(None);
        let mut worker = WorkerState::new(&options);

        // When
        let refused = search_one(
            &candidate(&alias),
            &options,
            &regex,
            &cancel,
            &identities,
            &mut worker,
        )
        .unwrap();
        let control = search_one(
            &candidate(&plain),
            &options,
            &regex,
            &cancel,
            &identities,
            &mut worker,
        )
        .unwrap();

        // Then: nothing of the identity is read and the skip is reported; a normal file is still searched
        assert_eq!(refused.matching, 0);
        assert!(refused.rows.is_empty());
        let warning = refused.warning.expect("a refused file is reported");
        assert!(
            warning.message.starts_with("IDENTITY_FILE_REFUSED"),
            "{}",
            warning.message
        );
        assert_eq!(control.matching, 1);
        assert!(control.warning.is_none());
    }
}
