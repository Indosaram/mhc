//! Port of senpi packages/coding-agent/src/core/session-cwd.ts.

use std::fmt;
use std::path::{Path, PathBuf};

use maho_support::rename_over;

use crate::session_file_replace::{RenameFn, run_rename};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCwdIssue {
    pub session_file: Option<String>,
    pub session_cwd: String,
    pub fallback_cwd: String,
}

/// The slice of SessionManager this module reads.
pub trait SessionCwdSource {
    fn get_cwd(&self) -> &str;
    fn get_session_file(&self) -> Option<&str>;
}

impl SessionCwdSource for crate::session_manager::SessionManager {
    fn get_cwd(&self) -> &str {
        self.cwd()
    }
    fn get_session_file(&self) -> Option<&str> {
        self.session_file()
    }
}

pub fn get_missing_session_cwd_issue(
    session_manager: &dyn SessionCwdSource,
    fallback_cwd: &str,
) -> Option<SessionCwdIssue> {
    let session_file = session_manager.get_session_file()?;
    let session_cwd = session_manager.get_cwd();
    if session_cwd.is_empty() || Path::new(session_cwd).exists() {
        return None;
    }
    Some(SessionCwdIssue {
        session_file: Some(session_file.to_owned()),
        session_cwd: session_cwd.to_owned(),
        fallback_cwd: fallback_cwd.to_owned(),
    })
}

pub fn format_missing_session_cwd_error(issue: &SessionCwdIssue) -> String {
    let session_file = issue
        .session_file
        .as_ref()
        .map(|file| format!("\nSession file: {file}"))
        .unwrap_or_default();
    format!(
        "Stored session working directory does not exist: {}{session_file}\nCurrent working directory: {}",
        issue.session_cwd, issue.fallback_cwd
    )
}

pub fn format_missing_session_cwd_prompt(issue: &SessionCwdIssue) -> String {
    format!(
        "cwd from session file does not exist\n{}\n\ncontinue in current cwd\n{}",
        issue.session_cwd, issue.fallback_cwd
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingSessionCwdError {
    pub issue: SessionCwdIssue,
}

impl fmt::Display for MissingSessionCwdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&format_missing_session_cwd_error(&self.issue))
    }
}

impl std::error::Error for MissingSessionCwdError {}

pub fn assert_session_cwd_exists(
    session_manager: &dyn SessionCwdSource,
    fallback_cwd: &str,
) -> Result<(), MissingSessionCwdError> {
    match get_missing_session_cwd_issue(session_manager, fallback_cwd) {
        Some(issue) => Err(MissingSessionCwdError { issue }),
        None => Ok(()),
    }
}

/// A session cwd that exists but is not a folder (a file, a socket): its tools could not run there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCwdNotDirectoryIssue {
    pub session_file: Option<String>,
    pub session_cwd: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCwdNotDirectoryError {
    pub issue: SessionCwdNotDirectoryIssue,
}

impl fmt::Display for SessionCwdNotDirectoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let session_file = self
            .issue
            .session_file
            .as_ref()
            .map(|file| format!("\nSession file: {file}"))
            .unwrap_or_default();
        write!(
            f,
            "Session working directory is not a directory: {}{session_file}",
            self.issue.session_cwd
        )
    }
}

impl std::error::Error for SessionCwdNotDirectoryError {}

#[derive(Debug, thiserror::Error)]
pub enum SessionCwdError {
    #[error(transparent)]
    Missing(#[from] MissingSessionCwdError),
    #[error(transparent)]
    NotDirectory(#[from] SessionCwdNotDirectoryError),
}

/// Async version of session cwd validation (`senpi` `assertSessionCwdExists`): checks both
/// existence and that an existing cwd is a directory.
pub async fn assert_session_cwd_exists_async(
    session_manager: &dyn SessionCwdSource,
    fallback_cwd: &str,
) -> Result<(), SessionCwdError> {
    assert_session_cwd_exists(session_manager, fallback_cwd)?;
    let session_cwd = session_manager.get_cwd();
    if !session_cwd.is_empty()
        && let Ok(meta) = tokio::fs::metadata(session_cwd).await
        && !meta.is_dir()
    {
        return Err(SessionCwdNotDirectoryError {
            issue: SessionCwdNotDirectoryIssue {
                session_file: session_manager.get_session_file().map(str::to_owned),
                session_cwd: session_cwd.to_owned(),
            },
        }
        .into());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Asynchronous session rebind I/O (senpi packages/coding-agent/src/core/session-rebind.ts)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionHeaderLine {
    #[serde(rename = "type")]
    pub entry_type: String,
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

pub async fn read_session_cwd(
    session_file: impl AsRef<Path>,
) -> Result<Option<String>, std::io::Error> {
    let header = read_header(session_file.as_ref()).await?;
    Ok(header.cwd.filter(|s| !s.is_empty()))
}

/// senpi `readRecordedRepositoryIdentity`: the newest valid `repository-identity` entry, read asynchronously.
pub async fn read_recorded_repository_identity(
    session_file: &Path,
) -> Option<crate::session_move::bundle::RepositoryIdentity> {
    let mut recorded = None;
    for entry in crate::session_entry_file::load_entries_from_file_async(session_file, None).await {
        if entry.get("type").and_then(serde_json::Value::as_str) == Some("custom")
            && entry.get("customType").and_then(serde_json::Value::as_str)
                == Some("repository-identity")
        {
            recorded = entry
                .get("data")
                .and_then(crate::session_move::bundle::parse_repository_identity)
                .or(recorded);
        }
    }
    recorded
}

async fn path_exists(path: &Path) -> bool {
    tokio::fs::try_exists(path).await.unwrap_or(false)
}

fn parse_header(
    first_line: &str,
    session_file: &Path,
) -> Result<SessionHeaderLine, std::io::Error> {
    let header: SessionHeaderLine = serde_json::from_str(first_line).map_err(|error| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("Cannot rebind session: {error}"),
        )
    })?;
    if header.entry_type != "session" {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "Cannot rebind session: {} does not start with a session header",
                session_file.display()
            ),
        ));
    }
    Ok(header)
}

async fn read_header_line(
    session_file: &Path,
) -> Result<(SessionHeaderLine, String), std::io::Error> {
    let content = tokio::fs::read_to_string(session_file).await?;
    let (first_line, rest) = match content.find('\n') {
        Some(pos) => (&content[..pos], content[pos + 1..].to_string()),
        None => (content.as_str(), String::new()),
    };
    Ok((parse_header(first_line, session_file)?, rest))
}

const HEADER_CHUNK_BYTES: usize = 64 * 1024;

/// The header alone: reads up to the first newline, never the transcript after it.
async fn read_header(session_file: &Path) -> Result<SessionHeaderLine, std::io::Error> {
    use tokio::io::AsyncReadExt;
    let mut file = tokio::fs::File::open(session_file).await?;
    let mut line = Vec::new();
    let mut buffer = vec![0u8; HEADER_CHUNK_BYTES];
    loop {
        let read = file.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        let chunk = &buffer[..read];
        match chunk.iter().position(|byte| *byte == b'\n') {
            Some(newline) => {
                line.extend_from_slice(&chunk[..newline]);
                break;
            }
            None => line.extend_from_slice(chunk),
        }
    }
    parse_header(&String::from_utf8_lossy(&line), session_file)
}

// The header read happens before the move lock: a missing source next to an existing target means the move
// is already done (`None`).
async fn read_header_before_lock(
    source: &Path,
    target: &Path,
) -> Result<Option<SessionHeaderLine>, std::io::Error> {
    match read_header(source).await {
        Ok(header) => Ok(Some(header)),
        Err(err)
            if err.kind() == std::io::ErrorKind::NotFound
                && target != source
                && path_exists(target).await =>
        {
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

/// A concurrent rebind writes the target before it removes the source: no source next to a target means done.
async fn moved_already(source: &Path, target: &Path) -> bool {
    !path_exists(source).await && path_exists(target).await
}

#[cfg(test)]
async fn move_session_file(
    source: &Path,
    target: &Path,
    cwd: &str,
) -> Result<std::path::PathBuf, std::io::Error> {
    move_session_file_with_hook::<futures::future::Ready<Result<(), std::io::Error>>>(
        source,
        target,
        cwd,
        None,
        rename_over,
    )
    .await
}

async fn move_session_file_with_hook<F>(
    source: &Path,
    target: &Path,
    cwd: &str,
    before_rename: Option<F>,
    rename: RenameFn,
) -> Result<std::path::PathBuf, std::io::Error>
where
    F: std::future::Future<Output = Result<(), std::io::Error>>,
{
    if target != source && moved_already(source, target).await {
        return Ok(target.to_path_buf());
    }
    let (mut header, rest) = read_header_line(source).await?;
    if target != source && path_exists(target).await {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("Cannot rebind session: {} already exists", target.display()),
        ));
    }
    let target_dir = target.parent().unwrap_or_else(|| Path::new("."));
    tokio::fs::create_dir_all(target_dir).await?;

    let filename = source.file_name().unwrap_or_default().to_string_lossy();
    let temp_name = format!(".{filename}.rebind-{}.tmp", std::process::id());
    let temp_path = target_dir.join(temp_name);

    header.cwd = Some(cwd.to_owned());
    let mut serialized = serde_json::to_string(&header)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    serialized.push('\n');
    serialized.push_str(&rest);

    // What this rebind has put in place so far, for the way back.
    let mut written = temp_path.as_path();
    let mut moved_sidecars = Vec::new();
    let rebound = async {
        tokio::fs::write(&temp_path, serialized.as_bytes()).await?;
        if target != source {
            move_session_sidecars(
                source.parent().unwrap_or_else(|| Path::new(".")),
                target_dir,
                &header.id,
                rename,
                &mut moved_sidecars,
            )
            .await?;
        }
        if let Some(hook) = before_rename {
            hook.await?;
        }
        run_rename(rename, &temp_path, target).await?;
        if target != source {
            written = target;
            remove_file_if_present(source).await?;
        }
        Ok::<(), std::io::Error>(())
    }
    .await;
    match rebound {
        Ok(()) => Ok(target.to_path_buf()),
        Err(error) => Err(undo_rebind(error, written, &moved_sidecars, rename).await),
    }
}

/// Puts a session back where a failed rebind took it from: `written` is the new session file, still
/// under its temporary name or already at the target. What cannot be put back is told with the error.
async fn undo_rebind(
    error: std::io::Error,
    written: &Path,
    moved_sidecars: &[(PathBuf, PathBuf)],
    rename: RenameFn,
) -> std::io::Error {
    let mut left = Vec::new();
    if let Err(cleanup) = remove_file_if_present(written).await {
        left.push(format!("cannot remove {}: {cleanup}", written.display()));
    }
    for (from, to) in moved_sidecars.iter().rev() {
        if let Err(restore) = move_path(to, from, rename, &mut Vec::new()).await {
            left.push(format!(
                "cannot move {} back to {}: {restore}",
                to.display(),
                from.display()
            ));
        }
    }
    if left.is_empty() {
        return error;
    }
    with_note(error, &left.join("; "))
}

async fn remove_file_if_present(path: &Path) -> Result<(), std::io::Error> {
    match tokio::fs::remove_file(path).await {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

// Per-session extension state lives at `<sessionDir>/extensions/<extension>/<encoded id>.json`
// (goal, loop, terminal monitors); without it a rebound session would lose its goal and monitors.
// Each `(from, to)` that moved is added to `moved`, also when a later one fails.
async fn move_session_sidecars(
    from_dir: &Path,
    to_dir: &Path,
    session_id: &str,
    rename: RenameFn,
    moved: &mut Vec<(PathBuf, PathBuf)>,
) -> Result<(), std::io::Error> {
    let extensions_dir = from_dir.join("extensions");
    let sidecar_name = format!(
        "{}.json",
        crate::session_sidecar_store::encoded_session_id(session_id)
    );
    if path_exists(&extensions_dir).await {
        let mut entries = tokio::fs::read_dir(&extensions_dir).await?;
        while let Some(extension) = entries.next_entry().await? {
            if !extension.file_type().await?.is_dir() {
                continue;
            }
            let from = extension.path().join(&sidecar_name);
            if path_exists(&from).await {
                let to = to_dir
                    .join("extensions")
                    .join(extension.file_name())
                    .join(&sidecar_name);
                move_path(&from, &to, rename, moved).await?;
            }
        }
    }
    let blobs = from_dir.join("resident-blobs").join(session_id);
    if path_exists(&blobs).await {
        let to = to_dir.join("resident-blobs").join(session_id);
        move_path(&blobs, &to, rename, moved).await?;
    }
    Ok(())
}

/// A hidden name beside `path`, so a rename between the two stays on one file system.
fn hidden_sibling(path: &Path) -> PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!(".{name}.{}.tmp", uuid::Uuid::new_v4()))
}

/// Moves `from` to `to` and adds each part that moved to `moved`. A `to` that exists was left by an
/// interrupted rebind, and the session went on with `from` since: a file of `from` replaces it, and
/// what only a folder at `to` holds stays there.
fn move_path<'a>(
    from: &'a Path,
    to: &'a Path,
    rename: RenameFn,
    moved: &'a mut Vec<(PathBuf, PathBuf)>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), std::io::Error>> + Send + 'a>> {
    Box::pin(async move {
        let from_is_dir = tokio::fs::metadata(from).await?.is_dir();
        if from_is_dir && tokio::fs::metadata(to).await.is_ok_and(|to| to.is_dir()) {
            let mut entries = tokio::fs::read_dir(from).await?;
            let mut names = Vec::new();
            while let Some(entry) = entries.next_entry().await? {
                names.push(entry.file_name());
            }
            for name in names {
                move_path(&from.join(&name), &to.join(&name), rename, moved).await?;
            }
            // An empty folder that stays behind holds nothing.
            let _ = tokio::fs::remove_dir(from).await;
            return Ok(());
        }
        if let Some(parent) = to.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        match run_rename(rename, from, to).await {
            // `ErrorKind::CrossesDevices` keeps this platform-portable (raw errno 18 is Linux-only).
            Err(error) if error.kind() == std::io::ErrorKind::CrossesDevices => {
                move_across_devices(from, to, rename).await?;
            }
            result => result?,
        }
        moved.push((from.to_owned(), to.to_owned()));
        Ok(())
    })
}

/// Copies `from` beside `to` and then only renames, so each of the two names holds all files or none:
/// `from` stays whole until `to` is, and an error leaves `from` whole.
async fn move_across_devices(
    from: &Path,
    to: &Path,
    rename: RenameFn,
) -> Result<(), std::io::Error> {
    let staged = hidden_sibling(to);
    let copied = match copy_tree(from, &staged).await {
        Ok(()) => run_rename(rename, &staged, to).await,
        Err(error) => Err(error),
    };
    if let Err(error) = copied {
        return Err(discard(error, &staged).await);
    }
    let aside = hidden_sibling(from);
    if let Err(error) = run_rename(rename, from, &aside).await {
        // The copy is not the session's state: take it away in one step too.
        return Err(match run_rename(rename, to, &staged).await {
            Ok(()) => discard(error, &staged).await,
            Err(kept) => with_note(error, &format!("a copy stays at {}: {kept}", to.display())),
        });
    }
    if let Err(error) = remove_tree(&aside).await {
        // The move is complete; only the old files take up space.
        crate::hidden_stdout_log::append_debug_note(&format!(
            "cannot remove {} after a session move: {error}",
            aside.display()
        ));
    }
    Ok(())
}

async fn discard(error: std::io::Error, path: &Path) -> std::io::Error {
    match remove_tree(path).await {
        Err(kept) if kept.kind() != std::io::ErrorKind::NotFound => {
            with_note(error, &format!("cannot remove {}: {kept}", path.display()))
        }
        _ => error,
    }
}

fn with_note(error: std::io::Error, note: &str) -> std::io::Error {
    std::io::Error::new(error.kind(), format!("{error}; {note}"))
}

async fn remove_tree(path: &Path) -> Result<(), std::io::Error> {
    if tokio::fs::metadata(path).await?.is_dir() {
        tokio::fs::remove_dir_all(path).await
    } else {
        tokio::fs::remove_file(path).await
    }
}

fn copy_tree<'a>(
    from: &'a Path,
    to: &'a Path,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), std::io::Error>> + Send + 'a>> {
    Box::pin(async move {
        if !tokio::fs::metadata(from).await?.is_dir() {
            tokio::fs::copy(from, to).await?;
            return Ok(());
        }
        tokio::fs::create_dir_all(to).await?;
        let mut entries = tokio::fs::read_dir(from).await?;
        while let Some(entry) = entries.next_entry().await? {
            copy_tree(&entry.path(), &to.join(entry.file_name())).await?;
        }
        Ok(())
    })
}

pub async fn rebind_session_file(
    source_path: &Path,
    target_cwd: &Path,
    session_dir: Option<&Path>,
    move_lock_wait_ms: Option<u64>,
    probes: &dyn crate::session_holder_records::SessionHolderProbes,
) -> Result<std::path::PathBuf, std::io::Error> {
    rebind_session_file_with_hook::<futures::future::Ready<Result<(), std::io::Error>>>(
        source_path,
        target_cwd,
        session_dir,
        move_lock_wait_ms,
        None,
        probes,
    )
    .await
}

pub async fn rebind_session_file_with_hook<F>(
    source_path: &Path,
    target_cwd: &Path,
    session_dir: Option<&Path>,
    _move_lock_wait_ms: Option<u64>,
    before_rename: Option<F>,
    probes: &dyn crate::session_holder_records::SessionHolderProbes,
) -> Result<std::path::PathBuf, std::io::Error>
where
    F: std::future::Future<Output = Result<(), std::io::Error>>,
{
    let source = tokio::fs::canonicalize(source_path)
        .await
        .map(crate::paths::strip_verbatim_prefix)
        .unwrap_or_else(|_| source_path.to_path_buf());
    let cwd = tokio::fs::canonicalize(target_cwd)
        .await
        .map(crate::paths::strip_verbatim_prefix)
        .unwrap_or_else(|_| target_cwd.to_path_buf());
    let default_dir = crate::session_manager::get_default_session_dir(&cwd.to_string_lossy());
    let target_dir = session_dir
        .map(|d| d.to_path_buf())
        .unwrap_or_else(|| std::path::PathBuf::from(default_dir));

    let filename = source.file_name().unwrap_or_default();
    let target = target_dir.join(filename);

    if target != source && moved_already(&source, &target).await {
        return Ok(target);
    }

    let Some(header) = read_header_before_lock(&source, &target).await? else {
        return Ok(target);
    };

    // senpi `withSessionMoveLock`: a session another live process holds is refused with
    // `SessionHeldError` naming it, instead of being moved out from under it. The holders are read
    // under the move lock, so one that appeared just before it is still named.
    let held = |holders: Vec<crate::session_holder_records::SessionHolder>| {
        std::io::Error::other(crate::session_hold_errors::SessionHeldError::new(
            source.to_string_lossy(),
            holders,
        ))
    };
    let moved = crate::session_move::session_lock::with_session_move_lock(
        &source,
        async {
            let holders = match live_holders_of(&source, &header.id, probes).await {
                Ok(holders) => holders,
                Err(error) => return Ok(Err(error)),
            };
            if !holders.is_empty() {
                return Ok(Err(held(holders)));
            }
            Ok(move_session_file_with_hook(
                &source,
                &target,
                &cwd.to_string_lossy(),
                before_rename,
                rename_over,
            )
            .await)
        },
        None,
    )
    .await;
    match moved {
        Ok(result) => result,
        // The lock itself refused because a live holder or another mover has the session: name the holders
        // when there are any, as the typed check inside the lock would have.
        Err(lock_error) => {
            let holders = live_holders_of(&source, &header.id, probes).await?;
            if holders.is_empty() {
                Err(std::io::Error::other(lock_error))
            } else {
                Err(held(holders))
            }
        }
    }
}

async fn live_holders_of(
    session_file: &Path,
    session_id: &str,
    probes: &dyn crate::session_holder_records::SessionHolderProbes,
) -> Result<Vec<crate::session_holder_records::SessionHolder>, std::io::Error> {
    crate::session_holder_records::live_session_holders(session_file, session_id, probes)
        .await
        .map_err(|error| std::io::Error::other(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Source {
        cwd: String,
        session_file: Option<String>,
    }

    impl SessionCwdSource for Source {
        fn get_cwd(&self) -> &str {
            &self.cwd
        }
        fn get_session_file(&self) -> Option<&str> {
            self.session_file.as_deref()
        }
    }

    #[test]
    fn an_existing_cwd_is_not_an_issue() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = Source {
            cwd: dir.path().to_string_lossy().into_owned(),
            session_file: Some("/s.jsonl".into()),
        };
        assert!(get_missing_session_cwd_issue(&source, "/fallback").is_none());
    }

    #[test]
    fn a_missing_session_file_is_not_an_issue() {
        let source = Source {
            cwd: "/definitely/missing".into(),
            session_file: None,
        };
        assert!(get_missing_session_cwd_issue(&source, "/fallback").is_none());
    }

    #[test]
    fn a_missing_cwd_is_reported_with_the_fallback() {
        let source = Source {
            cwd: "/definitely/missing".into(),
            session_file: Some("/s.jsonl".into()),
        };
        let issue = get_missing_session_cwd_issue(&source, "/fallback").expect("issue");
        assert_eq!(issue.session_cwd, "/definitely/missing");
        assert_eq!(issue.fallback_cwd, "/fallback");
        assert!(format_missing_session_cwd_error(&issue).contains("Session file: /s.jsonl"));
        assert!(format_missing_session_cwd_prompt(&issue).contains("continue in current cwd"));
    }

    #[test]
    fn assert_returns_the_typed_error() {
        let source = Source {
            cwd: "/definitely/missing".into(),
            session_file: Some("/s.jsonl".into()),
        };
        assert!(assert_session_cwd_exists(&source, "/fallback").is_err());
    }

    #[tokio::test]
    async fn read_session_cwd_reads_header() {
        let dir = tempfile::tempdir().expect("tempdir");
        let session_file = dir.path().join("session.jsonl");
        tokio::fs::write(&session_file, b"{\"type\":\"session\",\"id\":\"s1\",\"cwd\":\"/my/project\"}\n{\"type\":\"message\"}\n").await.expect("write");
        let cwd = read_session_cwd(&session_file)
            .await
            .expect("read")
            .expect("cwd");
        assert_eq!(cwd, "/my/project");
    }

    #[tokio::test]
    async fn the_header_read_stops_at_the_first_newline() {
        let dir = tempfile::tempdir().expect("tempdir");
        let session_file = dir.path().join("session.jsonl");
        // A second line that is not valid UTF-8 JSON would fail a whole-file read_to_string.
        let mut bytes = b"{\"type\":\"session\",\"id\":\"s1\",\"cwd\":\"/p\"}\n".to_vec();
        bytes.extend_from_slice(&[0xff; 200_000]);
        tokio::fs::write(&session_file, &bytes)
            .await
            .expect("write");
        assert_eq!(
            read_session_cwd(&session_file)
                .await
                .expect("read")
                .as_deref(),
            Some("/p")
        );
    }

    #[tokio::test]
    async fn a_move_another_rebind_already_finished_returns_its_target() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("old/s.jsonl");
        let target = dir.path().join("new/s.jsonl");
        tokio::fs::create_dir_all(target.parent().expect("parent"))
            .await
            .expect("dir");
        tokio::fs::write(&target, b"{\"type\":\"session\",\"id\":\"s1\"}\n")
            .await
            .expect("write");
        assert!(
            read_header_before_lock(&source, &target)
                .await
                .expect("read")
                .is_none()
        );
        assert_eq!(
            move_session_file(&source, &target, "/new")
                .await
                .expect("done"),
            target
        );
    }

    #[tokio::test]
    async fn rebinding_moves_extension_sidecars_and_resident_blobs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src = dir.path().join("old/s.jsonl");
        let dst = dir.path().join("new/s.jsonl");
        tokio::fs::create_dir_all(dir.path().join("old/extensions/goal"))
            .await
            .expect("dir");
        tokio::fs::create_dir_all(dir.path().join("old/resident-blobs/s1"))
            .await
            .expect("dir");
        let sidecar = format!(
            "{}.json",
            crate::session_sidecar_store::encoded_session_id("s1")
        );
        tokio::fs::write(dir.path().join("old/extensions/goal").join(&sidecar), b"{}")
            .await
            .expect("write");
        tokio::fs::write(dir.path().join("old/resident-blobs/s1/blob"), b"x")
            .await
            .expect("write");
        tokio::fs::write(
            &src,
            b"{\"type\":\"session\",\"id\":\"s1\",\"cwd\":\"/old\"}\n",
        )
        .await
        .expect("write");
        move_session_file(&src, &dst, "/new").await.expect("move");
        assert!(
            dir.path()
                .join("new/extensions/goal")
                .join(&sidecar)
                .exists()
        );
        assert!(dir.path().join("new/resident-blobs/s1/blob").exists());
        assert!(!dir.path().join("old/resident-blobs/s1").exists());
    }

    #[tokio::test]
    async fn the_recorded_repository_identity_is_the_newest_valid_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("s.jsonl");
        let root = "a".repeat(40);
        tokio::fs::write(
            &file,
            format!(
                "{}\n{}\n",
                serde_json::json!({"type":"session","id":"s1"}),
                serde_json::json!({"type":"custom","customType":"repository-identity","data":{"rootCommits":[root]}})
            ),
        )
        .await
        .expect("write");
        let identity = read_recorded_repository_identity(&file)
            .await
            .expect("identity");
        assert_eq!(identity.root_commits, vec![root]);
    }

    #[tokio::test]
    async fn move_session_file_updates_cwd_and_preserves_rest() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src = dir.path().join("source.jsonl");
        let dst = dir.path().join("sub").join("target.jsonl");
        tokio::fs::write(&src, b"{\"type\":\"session\",\"id\":\"s1\",\"cwd\":\"/old\"}\n{\"type\":\"message\",\"content\":\"hi\"}\n").await.expect("write");
        let result = move_session_file(&src, &dst, "/new").await.expect("move");
        assert_eq!(result, dst);
        assert!(!src.exists());
        assert!(dst.exists());
        let content = tokio::fs::read_to_string(&dst).await.expect("read");
        assert!(content.contains("\"cwd\":\"/new\""));
        assert!(content.contains("\"content\":\"hi\""));
    }

    #[tokio::test]
    async fn move_session_file_preserves_header_metadata_and_fork_provenance() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src = dir.path().join("source.jsonl");
        let dst = dir.path().join("sub").join("target.jsonl");
        let original_header = r#"{"type":"session","version":3,"id":"s1","timestamp":"2026-10-16T00:00:00.000Z","cwd":"/old","parentSession":"/p.jsonl","forkedFromLeafId":"leaf-1"}"#;
        tokio::fs::write(
            &src,
            format!("{original_header}\n{{\"type\":\"message\",\"content\":\"hi\"}}\n"),
        )
        .await
        .expect("write");
        let result = move_session_file(&src, &dst, "/new").await.expect("move");
        assert_eq!(result, dst);
        let content = tokio::fs::read_to_string(&dst).await.expect("read");
        let first_line = content.lines().next().expect("first line");
        let parsed: serde_json::Value = serde_json::from_str(first_line).expect("json");
        assert_eq!(parsed["cwd"], "/new");
        assert_eq!(parsed["version"], 3);
        assert_eq!(parsed["timestamp"], "2026-10-16T00:00:00.000Z");
        assert_eq!(parsed["parentSession"], "/p.jsonl");
        assert_eq!(parsed["forkedFromLeafId"], "leaf-1");
    }

    struct Probes {
        ended: bool,
        boot_at_ms: u64,
    }

    #[async_trait::async_trait]
    impl crate::schedule::runner_lease::ProcessProbes for Probes {
        fn own_identity(&self) -> crate::schedule::store::RunnerIdentity {
            crate::schedule::store::RunnerIdentity {
                pid: u32::MAX,
                process_started_at_ms: 1,
            }
        }
        fn boot_at_ms(&self) -> u64 {
            self.boot_at_ms
        }
        fn now(&self) -> u64 {
            0
        }
        fn pid_alive(&self, _pid: u32) -> crate::schedule::Result<bool> {
            Ok(true)
        }
        fn delivery_group_alive(&self, _pid: u32) -> crate::schedule::Result<bool> {
            Ok(false)
        }
        async fn process_start_ms(&self, _pid: u32) -> crate::schedule::Result<Option<u64>> {
            Ok(None)
        }
    }

    #[async_trait::async_trait]
    impl crate::session_holder_records::SessionHolderProbes for Probes {
        async fn holder_ended(
            &self,
            _generation: &crate::session_holder_records::HolderGeneration,
        ) -> bool {
            self.ended
        }
    }

    /// A session with extension state and blobs in `from`, to be moved to the returned target.
    fn session_with_sidecars(root: &Path) -> (PathBuf, PathBuf, [PathBuf; 2]) {
        let from = root.join("from");
        let sidecars = [
            from.join("extensions").join("goal").join("s1.json"),
            from.join("resident-blobs").join("s1").join("a.blob"),
        ];
        for sidecar in &sidecars {
            std::fs::create_dir_all(sidecar.parent().expect("parent")).expect("dir");
            std::fs::write(sidecar, "state").expect("sidecar");
        }
        let source = from.join("s.jsonl");
        std::fs::write(
            &source,
            "{\"type\":\"session\",\"id\":\"s1\",\"cwd\":\"/old\"}\n",
        )
        .expect("session");
        (source, root.join("to").join("s.jsonl"), sidecars)
    }

    fn assert_nothing_moved(source: &Path, target: &Path, sidecars: &[PathBuf]) {
        assert!(source.is_file());
        for sidecar in sidecars {
            assert_eq!(std::fs::read_to_string(sidecar).expect("sidecar"), "state");
        }
        for entry in std::fs::read_dir(target.parent().expect("parent")).expect("target dir") {
            let name = entry.expect("entry").file_name();
            assert!(!name.to_string_lossy().ends_with(".tmp"), "{name:?}");
        }
    }

    type NoHook = futures::future::Ready<Result<(), std::io::Error>>;

    #[tokio::test]
    async fn a_failed_sidecar_move_puts_the_session_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (source, target, sidecars) = session_with_sidecars(dir.path());
        // The extension state moves first; a file in the way of the blob folder stops the second move.
        let blocked = target.with_file_name("resident-blobs");
        std::fs::create_dir_all(target.parent().expect("parent")).expect("dir");
        std::fs::write(&blocked, "").expect("block");
        move_session_file_with_hook::<NoHook>(&source, &target, "/new", None, rename_over)
            .await
            .expect_err("blocked");
        assert_nothing_moved(&source, &target, &sidecars);
        assert!(!target.exists());
        std::fs::remove_file(&blocked).expect("unblock");
        move_session_file_with_hook::<NoHook>(&source, &target, "/new", None, rename_over)
            .await
            .expect("a second try works");
        assert!(target.is_file() && !source.exists() && !sidecars[0].exists());
    }

    /// Two file systems: only a rename inside one folder works.
    fn across_devices(from: &Path, to: &Path) -> std::io::Result<()> {
        if from.parent() == to.parent() {
            std::fs::rename(from, to)
        } else {
            Err(std::io::ErrorKind::CrossesDevices.into())
        }
    }

    /// The same, while another program has the blobs under `from` open.
    fn with_locked_source(from: &Path, to: &Path) -> std::io::Result<()> {
        if from.ends_with("from/resident-blobs/s1") && from.parent() == to.parent() {
            return Err(std::io::Error::other("source locked"));
        }
        across_devices(from, to)
    }

    /// The same, while the copy at the target is open too.
    fn with_both_locked(from: &Path, to: &Path) -> std::io::Result<()> {
        if from.ends_with("to/resident-blobs/s1") {
            return Err(std::io::Error::other("copy locked"));
        }
        with_locked_source(from, to)
    }

    fn names(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .expect("dir")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    }

    #[tokio::test]
    async fn a_move_across_devices_leaves_nothing_behind() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (source, target, sidecars) = session_with_sidecars(dir.path());
        move_session_file_with_hook::<NoHook>(&source, &target, "/new", None, across_devices)
            .await
            .expect("moved");
        let blobs = dir.path().join("to").join("resident-blobs");
        assert_eq!(names(&blobs), ["s1"]);
        assert_eq!(names(&blobs.join("s1")), ["a.blob"]);
        assert!(names(&dir.path().join("from").join("resident-blobs")).is_empty());
        assert!(!source.exists() && !sidecars[0].exists());
    }

    #[tokio::test]
    async fn a_locked_source_on_another_device_stays_whole() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (source, target, sidecars) = session_with_sidecars(dir.path());
        let error = move_session_file_with_hook::<NoHook>(
            &source,
            &target,
            "/new",
            None,
            with_locked_source,
        )
        .await
        .expect_err("locked");
        assert_eq!(error.to_string(), "source locked");
        assert_nothing_moved(&source, &target, &sidecars);
        assert!(names(&dir.path().join("to").join("resident-blobs")).is_empty());
    }

    #[tokio::test]
    async fn a_copy_that_stays_is_named_and_a_retry_takes_the_source() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (source, target, sidecars) = session_with_sidecars(dir.path());
        let copy = dir.path().join("to").join("resident-blobs").join("s1");
        let error =
            move_session_file_with_hook::<NoHook>(&source, &target, "/new", None, with_both_locked)
                .await
                .expect_err("locked")
                .to_string();
        assert!(
            error.contains("source locked") && error.contains("copy locked"),
            "{error}"
        );
        assert!(error.contains(&copy.display().to_string()), "{error}");
        assert_nothing_moved(&source, &target, &sidecars);
        // The session goes on at the source before the retry.
        std::fs::write(&sidecars[1], "newer").expect("blob");
        std::fs::write(sidecars[1].with_file_name("b.blob"), "added").expect("blob");
        move_session_file_with_hook::<NoHook>(&source, &target, "/new", None, across_devices)
            .await
            .expect("retry");
        for (name, text) in [("a.blob", "newer"), ("b.blob", "added")] {
            assert_eq!(
                std::fs::read_to_string(copy.join(name)).expect("blob"),
                text
            );
        }
        assert!(!sidecars[1].exists());
    }

    #[tokio::test]
    async fn a_failed_final_rename_puts_the_session_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (source, target, sidecars) = session_with_sidecars(dir.path());
        // A folder that appears at the target after the check makes the rename fail.
        let block = async { std::fs::create_dir(&target) };
        move_session_file_with_hook(&source, &target, "/new", Some(block), rename_over)
            .await
            .expect_err("blocked");
        assert_nothing_moved(&source, &target, &sidecars);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_locked_blob_puts_the_session_back() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let (source, target, sidecars) = session_with_sidecars(dir.path());
        let lock = std::fs::File::options()
            .read(true)
            .share_mode(0)
            .open(&sidecars[1])
            .expect("lock");
        move_session_file_with_hook::<NoHook>(&source, &target, "/new", None, rename_over)
            .await
            .expect_err("locked");
        drop(lock);
        assert_nothing_moved(&source, &target, &sidecars);
        assert!(!target.exists());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_rebound_session_holds_no_verbatim_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let session_file = dir.path().join("s.jsonl");
        std::fs::write(
            &session_file,
            "{\"type\":\"session\",\"id\":\"s1\",\"cwd\":\"/old\"}\n",
        )
        .expect("write");
        let target_cwd = dir.path().join("new");
        std::fs::create_dir_all(&target_cwd).expect("target cwd");
        let moved = rebind_session_file(
            &session_file,
            &target_cwd,
            Some(&dir.path().join("sessions")),
            None,
            &Probes {
                ended: false,
                boot_at_ms: 0,
            },
        )
        .await
        .expect("rebind");
        assert!(!moved.to_string_lossy().starts_with(r"\\?\"), "{moved:?}");
        let text = std::fs::read_to_string(&moved).expect("read");
        let header: serde_json::Value =
            serde_json::from_str(text.lines().next().expect("header")).expect("json");
        let cwd = header["cwd"].as_str().expect("cwd");
        assert!(!cwd.starts_with(r"\\?\"), "{cwd}");
        assert!(cwd.ends_with("new"), "{cwd}");
    }

    #[tokio::test]
    async fn rebind_admits_when_generation_ended() {
        let dir = tempfile::tempdir().expect("tempdir");
        let session_file = std::fs::canonicalize(dir.path())
            .expect("real tempdir")
            .join("s.jsonl");
        tokio::fs::write(
            &session_file,
            b"{\"type\":\"session\",\"id\":\"s1\",\"cwd\":\"/old\"}\n",
        )
        .await
        .expect("write");
        // The holder record must name a pid the OS can confirm is dead: `with_session_move_lock`
        // runs its own native liveness scan of the holder directory ahead of `probes`, and that scan
        // has to let the step through so `holder_ended` -- not a reused real pid -- is what this test
        // exercises. A spawned-and-reaped child's pid is guaranteed dead and not yet recycled.
        #[cfg(unix)]
        let dead = std::process::Command::new("true").spawn();
        #[cfg(windows)]
        let dead = std::process::Command::new("cmd")
            .args(["/C", "exit", "0"])
            .spawn();
        let mut dead = dead.expect("spawn a short-lived child");
        let dead_pid = dead.id();
        dead.wait().expect("reap the child");
        let directory = crate::schedule::runner_lease::session_holders_dir(&session_file, "s1")
            .expect("holders dir");
        tokio::fs::create_dir_all(&directory)
            .await
            .expect("holders dir create");
        let boot_at_ms = crate::schedule::runner_lease::native_identity()
            .expect("native identity")
            .0;
        // `process_started_at_ms` is deliberately absent from the probes' view (`process_start_ms`
        // returns `None` below), which is what makes the record `unproven` rather than provably stale.
        std::fs::write(
            directory.join(format!("{dead_pid}.json")),
            serde_json::json!({"pid": dead_pid, "bootAtMs": boot_at_ms, "processStartedAtMs": 0})
                .to_string(),
        )
        .expect("write holder record");

        let target_cwd = dir.path().join("new");
        tokio::fs::create_dir_all(&target_cwd)
            .await
            .expect("target cwd");
        let target_dir = dir.path().join("target-sessions");

        // A probe without evidence that the holder's generation ended: the rebind is refused and
        // names the holder, exactly as a live, provable holder would be refused.
        let refused = rebind_session_file(
            &session_file,
            &target_cwd,
            Some(&target_dir),
            None,
            &Probes {
                ended: false,
                boot_at_ms,
            },
        )
        .await
        .expect_err("held");
        let held = refused
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<crate::session_hold_errors::SessionHeldError>())
            .expect("SessionHeldError");
        assert_eq!(held.holders.len(), 1);
        assert_eq!(held.holders[0].pid, dead_pid);
        assert!(
            session_file.exists(),
            "refused rebind must not move the file"
        );

        // The same lease, but a probe with positive evidence the holder's host generation ended:
        // the rebind proceeds.
        let moved = rebind_session_file(
            &session_file,
            &target_cwd,
            Some(&target_dir),
            None,
            &Probes {
                ended: true,
                boot_at_ms,
            },
        )
        .await
        .expect("rebind proceeds once the generation is proven ended");
        assert_eq!(moved, target_dir.join("s.jsonl"));
        assert!(!session_file.exists());
        assert!(moved.exists());
    }
}
