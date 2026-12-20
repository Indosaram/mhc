use super::sink::search_reader;
use crate::cancel::{CancelToken, Checkpoint};
use crate::identity::Identities;
use crate::walk::Candidate;
use crate::{GrepMatch, GrepOptions, GrepWarning};
use grep_regex::RegexMatcher;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

const READ_CHUNK: usize = 64 * 1024;

#[derive(Default)]
pub(super) struct FileResult {
    pub(super) rows: Vec<GrepMatch>,
    pub(super) matching: u32,
    pub(super) per_file_limit: bool,
    pub(super) binary: bool,
    pub(super) warning: Option<GrepWarning>,
}

/// Reads the whole file once through a fixed buffer. A NUL anywhere makes the
/// file binary, even past the point a capped search would stop reading.
fn contains_nul(file: &mut File, cancel: &CancelToken) -> io::Result<bool> {
    let mut buffer = vec![0_u8; READ_CHUNK];
    loop {
        cancel.check(Checkpoint::Read)?;
        let n = file.read(&mut buffer)?;
        if n == 0 {
            return Ok(false);
        }
        if memchr::memchr(0, &buffer[..n]).is_some() {
            return Ok(true);
        }
    }
}

/// Opens a candidate without ever blocking on a FIFO: a path that was a regular
/// file when enumerated can be replaced by a named pipe afterwards, and a plain
/// `File::open` would then wait for a writer forever, past cancellation and the
/// read timeout. The descriptor is verified to be a regular file by the caller.
fn open_candidate(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        // `O_NONBLOCK` is a stable part of the Linux/macOS ABI; using the raw value
        // keeps this crate free of a new dependency.
        #[cfg(target_os = "linux")]
        const O_NONBLOCK: i32 = 0o4000;
        #[cfg(not(target_os = "linux"))]
        const O_NONBLOCK: i32 = 0x0004;
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, O_NONBLOCK);
        options.open(path)
    }
    #[cfg(not(unix))]
    {
        File::open(path)
    }
}

fn search_file(
    candidate: &Candidate,
    options: &GrepOptions,
    regex: &RegexMatcher,
    cancel: &CancelToken,
    identities: &Identities,
) -> io::Result<FileResult> {
    cancel.check(Checkpoint::BeforeRead)?;
    let mut file = open_candidate(&candidate.path)?;
    let metadata = file.metadata()?;
    // The descriptor is what gets read, so it is what is checked: a candidate swapped for a hard link to an identity
    // after the walk is refused here, whatever its name (senpi#7528). The caller skips it with a warning.
    if let Some(identity) = identities.of_open_file(&file, &metadata)? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("IDENTITY_FILE_REFUSED {}", identity.display()),
        ));
    }
    if !metadata.is_file() {
        return Err(io::Error::other("candidate is no longer a regular file"));
    }
    // A late NUL must discard earlier matches in every output mode.
    if contains_nul(&mut file, cancel)? {
        return Ok(FileResult {
            binary: true,
            ..FileResult::default()
        });
    }
    cancel.check(Checkpoint::Read)?;
    file.seek(SeekFrom::Start(0))?;
    search_reader(candidate, options, regex, cancel, file)
}

pub(super) fn search_one(
    candidate: &Candidate,
    options: &GrepOptions,
    regex: &RegexMatcher,
    cancel: &CancelToken,
    identities: &Identities,
) -> io::Result<FileResult> {
    match search_file(candidate, options, regex, cancel, identities) {
        Ok(result) => Ok(result),
        Err(error) if cancel.is_aborted() || cancel.timed_out() => Err(error),
        // SAFETY-DIVERGENCE(crates/senpi-grep/src/search/read.rs): upstream returns `PermissionDenied`, the
        // refusal of an identity file, which fails the whole search; here the file is skipped with a warning
        // (docs/divergences.md, IDENTITY-ALIAS-SKIP).
        Err(error) => Ok(FileResult {
            warning: Some(GrepWarning {
                path: Some(candidate.display.clone()),
                code: "IO_ERROR".into(),
                message: error.to_string(),
            }),
            ..FileResult::default()
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::matcher;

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

        // When
        let refused = search_one(&candidate(&alias), &options, &regex, &cancel, &identities).unwrap();
        let control = search_one(&candidate(&plain), &options, &regex, &cancel, &identities).unwrap();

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
