//! Port of senpi packages/coding-agent/src/core/session-discovery.ts.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;

use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::paths::SameCwd;
use crate::session_summary_cache::{
    read_cached_session_summary, read_cached_session_summary_with_index,
};
use crate::session_summary_index::SessionSummaryIndex;

/// senpi `SessionListProgress`: `(loaded, total, rows)` as each session file is read. senpi passes
/// the sorted cumulative partial list at each publication; here `rows` carries only the rows
/// finished since the previous publication, so each row is cloned once.
pub type SessionListProgress<'a> = &'a mut dyn FnMut(usize, usize, Option<Vec<SessionInfo>>);

pub const MAX_CONCURRENT_SESSION_INFO_LOADS: usize = 10;
/// Loaded-row counts between partial-list publications: one directory, and every directory.
pub const CURRENT_SESSION_LIST_PUBLISH_INTERVAL: usize = 10;
pub const ALL_SESSION_LIST_PUBLISH_INTERVAL: usize = 100;

#[derive(Debug, Clone, PartialEq)]
pub struct SessionInfo {
    pub path: String,
    pub id: String,
    pub cwd: String,
    pub name: Option<String>,
    pub parent_session_path: Option<String>,
    pub created: DateTime<Utc>,
    pub modified: DateTime<Utc>,
    pub message_count: usize,
    pub first_message: String,
    pub all_messages_text: String,
    /// Latest repository identity the session recorded (see `repository_identity`).
    pub repository_identity: Option<crate::session_move::bundle::RepositoryIdentity>,
    /// Set on sessions of the current repository recorded at a path that no longer exists.
    pub moved: bool,
}

fn resolve_modified(
    activity_time: Option<i64>,
    header: &Value,
    mtime: DateTime<Utc>,
) -> DateTime<Utc> {
    if let Some(activity) = activity_time.filter(|activity| *activity > 0) {
        return DateTime::<Utc>::from_timestamp_millis(activity).unwrap_or(mtime);
    }
    let header_time = header
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(|stamp| DateTime::parse_from_rfc3339(stamp).ok())
        .map(|parsed| parsed.with_timezone(&Utc));
    header_time.unwrap_or(mtime)
}

/// Builds one picker row from a session file's exact summary, or None when the file is not a
/// session.
pub fn build_session_info(file_path: &str) -> Option<SessionInfo> {
    build_session_info_with_text(file_path, true)
}

fn build_session_info_with_text(file_path: &str, include_text: bool) -> Option<SessionInfo> {
    build_session_info_with_text_and_index(file_path, include_text, None)
}

fn build_session_info_with_text_and_index(
    file_path: &str,
    include_text: bool,
    index: Option<&Mutex<SessionSummaryIndex>>,
) -> Option<SessionInfo> {
    let cached = match index {
        Some(index) => read_cached_session_summary_with_index(file_path, Some(index))?,
        None => read_cached_session_summary(file_path)?,
    };
    let header = &cached.summary.header;
    let created = header
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(|stamp| DateTime::parse_from_rfc3339(stamp).ok())
        .map(|parsed| parsed.with_timezone(&Utc))
        .unwrap_or(cached.mtime);
    Some(SessionInfo {
        path: file_path.to_owned(),
        id: header
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        cwd: header
            .get("cwd")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        name: cached.summary.name.clone(),
        parent_session_path: header
            .get("parentSession")
            .and_then(Value::as_str)
            .map(str::to_owned),
        created,
        modified: resolve_modified(cached.summary.last_activity_time, header, cached.mtime),
        message_count: cached.summary.message_count,
        first_message: if cached.summary.first_user_message.is_empty() {
            "(no messages)".to_owned()
        } else {
            cached.summary.first_user_message.clone()
        },
        all_messages_text: if include_text {
            cached.summary.all_messages_text.clone()
        } else {
            String::new()
        },
        repository_identity: cached
            .summary
            .repository_identity
            .as_ref()
            .and_then(crate::session_move::bundle::parse_repository_identity),
        moved: false,
    })
}

/// Builds picker rows for an explicit file list, dropping files that are not sessions. `on_loaded`
/// runs once per file, in completion order.
pub fn list_session_infos(
    files: &[String],
    on_loaded: impl FnMut(Option<&SessionInfo>),
) -> Vec<SessionInfo> {
    list_session_infos_with_text(files, true, on_loaded)
}

/// senpi `buildSessionInfosWithConcurrency`: up to [`MAX_CONCURRENT_SESSION_INFO_LOADS`] files load
/// at once, started in `files` order; the rows come back in `files` order.
fn list_session_infos_with_text(
    files: &[String],
    include_text: bool,
    on_loaded: impl FnMut(Option<&SessionInfo>),
) -> Vec<SessionInfo> {
    list_session_infos_with_text_and_indexes(files, include_text, None, on_loaded)
}

fn list_session_infos_with_text_and_indexes(
    files: &[String],
    include_text: bool,
    indexes: Option<&HashMap<PathBuf, Mutex<SessionSummaryIndex>>>,
    mut on_loaded: impl FnMut(Option<&SessionInfo>),
) -> Vec<SessionInfo> {
    let mut results: Vec<Option<SessionInfo>> = (0..files.len()).map(|_| None).collect();
    let next = AtomicUsize::new(0);
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        for _ in 0..MAX_CONCURRENT_SESSION_INFO_LOADS.min(files.len()) {
            let (sender, next) = (sender.clone(), &next);
            scope.spawn(move || {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(file) = files.get(index) else { break };
                    let dir_index = indexes.and_then(|map| {
                        Path::new(file).parent().and_then(|parent| map.get(parent))
                    });
                    if sender
                        .send((
                            index,
                            build_session_info_with_text_and_index(file, include_text, dir_index),
                        ))
                        .is_err()
                    {
                        break;
                    }
                }
            });
        }
        drop(sender);
        for (index, info) in receiver {
            on_loaded(info.as_ref());
            results[index] = info;
        }
    });
    results.into_iter().flatten().collect()
}

/// Builds picker rows for `files` and reports `(progress_offset + loaded, total)` per file. Rows
/// are published on the first file, every `interval` files and the last file (senpi's partial-list
/// publication points).
pub fn list_session_files(
    files: &[String],
    on_progress: Option<SessionListProgress<'_>>,
    progress_offset: usize,
    total: usize,
    interval: usize,
) -> Vec<SessionInfo> {
    list_session_files_with_index_dirs(files, None, on_progress, progress_offset, total, interval)
}

/// Same as [`list_session_files`], backing each directory in `index_dirs` with its on-disk
/// [`SessionSummaryIndex`] (stored in the mapped override dir when `Some`, or the sessions dir
/// itself when `None`) and persisting newly discovered summaries on completion.
pub fn list_session_files_with_index_dirs(
    files: &[String],
    index_dirs: Option<&HashMap<PathBuf, Option<String>>>,
    mut on_progress: Option<SessionListProgress<'_>>,
    progress_offset: usize,
    total: usize,
    interval: usize,
) -> Vec<SessionInfo> {
    let indexes: Option<HashMap<PathBuf, Mutex<SessionSummaryIndex>>> = index_dirs.map(|dirs| {
        dirs.iter()
            .map(|(dir, index_dir)| {
                let dir_str = dir.to_string_lossy();
                (
                    dir.clone(),
                    Mutex::new(SessionSummaryIndex::with_index_dir(
                        &dir_str,
                        None,
                        index_dir.as_deref(),
                    )),
                )
            })
            .collect()
    });
    let mut loaded = 0usize;
    let mut pending = Vec::new();
    let rows = list_session_infos_with_text_and_indexes(files, true, indexes.as_ref(), |info| {
        loaded += 1;
        let Some(progress) = on_progress.as_deref_mut() else {
            return;
        };
        pending.extend(info.cloned());
        let done = progress_offset + loaded;
        let publish = done == 1 || done.is_multiple_of(interval.max(1)) || done == total;
        progress(done, total, publish.then(|| std::mem::take(&mut pending)));
    });
    if let Some(indexes) = indexes {
        let mut by_dir: HashMap<PathBuf, Vec<String>> = HashMap::new();
        for file in files {
            if let Some(parent) = Path::new(file).parent() {
                by_dir
                    .entry(parent.to_path_buf())
                    .or_default()
                    .push(file.clone());
            }
        }
        for (dir, index) in indexes {
            let present = by_dir.remove(&dir).unwrap_or_default();
            index
                .into_inner()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .persist(&present);
        }
    }
    rows
}

/// Builds picker rows for every .jsonl file in one session directory.
pub fn list_sessions_from_dir(
    dir: &str,
    on_progress: Option<SessionListProgress<'_>>,
    progress_offset: usize,
    progress_total: Option<usize>,
) -> Vec<SessionInfo> {
    list_sessions_from_dir_with_index_dir(dir, on_progress, progress_offset, progress_total, None)
}

/// Builds picker rows for every .jsonl file in one session directory, keeping any summary index
/// cache under `index_dir` when provided (a read-only shared session store).
pub fn list_sessions_from_dir_with_index_dir(
    dir: &str,
    on_progress: Option<SessionListProgress<'_>>,
    progress_offset: usize,
    progress_total: Option<usize>,
    index_dir: Option<&str>,
) -> Vec<SessionInfo> {
    let dir_path = PathBuf::from(dir);
    let files = session_files_newest_first(std::slice::from_ref(&dir_path));
    let total = progress_total.unwrap_or(files.len());
    let mut index_dirs = HashMap::with_capacity(1);
    index_dirs.insert(dir_path, index_dir.map(str::to_owned));
    list_session_files_with_index_dirs(
        &files,
        Some(&index_dirs),
        on_progress,
        progress_offset,
        total,
        CURRENT_SESSION_LIST_PUBLISH_INTERVAL,
    )
}

/// Same rows as [`list_sessions_from_dir`] with `all_messages_text` left empty, for callers that
/// never search transcript text and should not copy it out of the summary cache.
pub fn list_sessions_from_dir_without_text(dir: &str) -> Vec<SessionInfo> {
    let dir_path = PathBuf::from(dir);
    let files = session_files_newest_first(std::slice::from_ref(&dir_path));
    let mut indexes = HashMap::with_capacity(1);
    indexes.insert(
        dir_path.clone(),
        Mutex::new(SessionSummaryIndex::with_index_dir(dir, None, None)),
    );
    let rows = list_session_infos_with_text_and_indexes(&files, false, Some(&indexes), |_| {});
    if let Some(index) = indexes.remove(&dir_path) {
        index
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .persist(&files);
    }
    rows
}

/// Which sessions of a directory a lookup for one cwd takes, by the cwd in their headers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CwdFilter {
    cwd: String,
    own_dir: bool,
}

impl CwdFilter {
    /// For a directory that several projects share: only sessions recorded in `cwd`.
    pub fn shared_dir(cwd: &str) -> Self {
        Self {
            cwd: cwd.to_owned(),
            own_dir: false,
        }
    }

    /// For the default directory of `cwd`: also sessions that recorded no cwd. Two cwds can fold to one
    /// default directory name, so it may hold sessions of another project.
    pub fn own_dir(cwd: &str) -> Self {
        Self {
            cwd: cwd.to_owned(),
            own_dir: true,
        }
    }

    pub fn is_own_dir(&self) -> bool {
        self.own_dir
    }

    pub(crate) fn matcher(&self) -> CwdMatcher {
        CwdMatcher {
            same: SameCwd::new(&self.cwd),
            own_dir: self.own_dir,
        }
    }
}

pub(crate) struct CwdMatcher {
    same: SameCwd,
    own_dir: bool,
}

impl CwdMatcher {
    pub(crate) fn accepts(&self, recorded: &str) -> bool {
        if recorded.is_empty() {
            self.own_dir
        } else {
            self.same.matches(recorded)
        }
    }
}

/// One directory participating in header-only session ID lookup.
#[derive(Debug, Clone)]
pub struct SessionLookupScope {
    pub dir: PathBuf,
    pub filter_cwd: Option<CwdFilter>,
    pub is_shared: bool,
}

/// Header-only session lookup across one or more scopes by exact header id, filename id, or (when
/// `!exact_only`) id prefix. Preserves `SessionManager::list` / `list_all` ranking semantics:
/// 1. Deduplicates shared-store candidates whose id or path already appears in a non-shared scope.
/// 2. Prioritizes exact header ID > filename ID > prefix ID across the combined scopes (so a
///    local prefix never beats a shared-store exact ID).
/// 3. Reads only session headers (with streaming fallback past 1 MiB); only when 2+ candidates tie
///    in the winning tier does it consult exact `SessionInfo.modified` (activity time -> header
///    timestamp -> mtime) to select the newest candidate.
pub fn find_session_by_id_in_scopes(
    scopes: &[SessionLookupScope],
    query: &str,
    exact_only: bool,
) -> Option<(String, String)> {
    let mut seen_paths = std::collections::HashSet::<String>::new();
    #[derive(Clone)]
    struct MatchCandidate {
        path: String,
        id: String,
        cwd: String,
        is_shared: bool,
    }
    let mut exact_id_matches: Vec<MatchCandidate> = Vec::new();
    let mut filename_id_matches: Vec<MatchCandidate> = Vec::new();
    let mut prefix_id_matches: Vec<MatchCandidate> = Vec::new();
    let mut own_ids = std::collections::HashSet::<String>::new();
    let mut own_paths = std::collections::HashSet::<String>::new();

    for scope in scopes {
        let filter = scope.filter_cwd.as_ref().map(CwdFilter::matcher);
        let files = session_files_newest_first(std::slice::from_ref(&scope.dir));
        for file in files {
            if !seen_paths.insert(file.clone()) {
                continue;
            }
            // PERF-DIVERGENCE(senpi session-manager.ts): upstream opens every session header; a
            // file whose name carries an id (`<timestamp>_<id>.jsonl`, written with its header id)
            // is opened only when that id can match the query, so a miss reads no headers.
            let name_id = crate::session_manager::session_file_name_id(&file);
            if let Some(name_id) = name_id.as_deref()
                && name_id != query
                && (exact_only || !name_id.starts_with(query))
            {
                continue;
            }
            let Some(header) = crate::session_manager::read_session_header_streaming(&file) else {
                continue;
            };
            let cwd = header
                .get("cwd")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if filter.as_ref().is_some_and(|filter| !filter.accepts(cwd)) {
                continue;
            }
            let Some(id) = header.get("id").and_then(Value::as_str) else {
                continue;
            };
            if !scope.is_shared {
                own_ids.insert(id.to_owned());
                own_paths.insert(file.clone());
            }
            let candidate = || MatchCandidate {
                path: file.clone(),
                id: id.to_owned(),
                cwd: cwd.to_owned(),
                is_shared: scope.is_shared,
            };
            if id == query {
                exact_id_matches.push(candidate());
            } else if name_id.as_deref() == Some(query) {
                filename_id_matches.push(candidate());
            } else if !exact_only && id.starts_with(query) {
                prefix_id_matches.push(candidate());
            }
        }
    }

    let filter_dedup = |mut candidates: Vec<MatchCandidate>| -> Vec<MatchCandidate> {
        candidates.retain(|candidate| {
            !(candidate.is_shared
                && (own_ids.contains(&candidate.id) || own_paths.contains(&candidate.path)))
        });
        candidates
    };

    let winning = [exact_id_matches, filename_id_matches, prefix_id_matches]
        .into_iter()
        .map(filter_dedup)
        .find(|tier| !tier.is_empty())?;

    if winning.len() == 1 {
        let only = winning.into_iter().next()?;
        return Some((only.path, only.cwd));
    }

    // Multiple candidates tie in the winning tier: resolve exact `SessionInfo.modified` (activity
    // time -> header timestamp -> mtime) only for those colliding files.
    let mut ranked: Vec<(DateTime<Utc>, String, String)> = winning
        .into_iter()
        .map(|candidate| {
            let modified = build_session_info_with_text(&candidate.path, false)
                .map(|info| info.modified)
                .or_else(|| {
                    std::fs::metadata(&candidate.path)
                        .and_then(|meta| meta.modified())
                        .ok()
                        .map(DateTime::<Utc>::from)
                })
                .unwrap_or(DateTime::<Utc>::UNIX_EPOCH);
            (modified, candidate.path, candidate.cwd)
        })
        .collect();
    ranked.sort_by_key(|(modified, _, _)| std::cmp::Reverse(*modified));
    ranked.into_iter().next().map(|(_, path, cwd)| (path, cwd))
}

/// Convenience wrapper over [`find_session_by_id_in_scopes`] for non-shared directories sharing one
/// optional `filter_cwd`.
pub fn find_session_by_id_in_dirs(
    dirs: &[PathBuf],
    query: &str,
    exact_only: bool,
    filter_cwd: Option<&CwdFilter>,
) -> Option<(String, String)> {
    let scopes: Vec<SessionLookupScope> = dirs
        .iter()
        .map(|dir| SessionLookupScope {
            dir: dir.clone(),
            filter_cwd: filter_cwd.cloned(),
            is_shared: false,
        })
        .collect();
    find_session_by_id_in_scopes(&scopes, query, exact_only)
}

/// Every .jsonl file directly inside `dirs`, newest modification time first.
///
/// Intentional mhc divergence: senpi starts row loads in readdir order, one directory after another.
/// mhc stats every file first (cheap next to parsing it) and starts loads newest first across all
/// `dirs`, so a progressive picker shows the sessions most likely to be resumed first. Listings
/// are still sorted by activity time afterwards, so only load and publication order differ.
pub fn session_files_newest_first(dirs: &[PathBuf]) -> Vec<String> {
    let mut files: Vec<(SystemTime, String)> = dirs
        .iter()
        .filter_map(|dir| std::fs::read_dir(dir).ok())
        .flat_map(|entries| entries.filter_map(Result::ok))
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("jsonl"))
        .map(|path| {
            let modified = std::fs::metadata(&path)
                .and_then(|metadata| metadata.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            (modified, path.to_string_lossy().into_owned())
        })
        .collect();
    files.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
    files.into_iter().map(|(_, path)| path).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn write(dir: &std::path::Path, name: &str, content: &str) -> String {
        let path = dir.join(name);
        std::fs::write(&path, content).expect("write");
        path.to_string_lossy().into_owned()
    }

    fn session_content() -> String {
        [
            json!({ "type": "session", "id": "s1", "timestamp": "2020-01-01T00:00:00.000Z", "cwd": "/w" }).to_string(),
            json!({ "type": "message", "message": { "role": "user", "content": "hi", "timestamp": 5 } }).to_string(),
        ]
        .join("\n")
    }

    #[test]
    fn builds_a_row_from_a_session_file() {
        crate::session_summary_cache::clear_session_summary_cache();
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = write(tmp.path(), "a.jsonl", &session_content());
        let info = build_session_info(&path).expect("info");
        assert_eq!(info.id, "s1");
        assert_eq!(info.cwd, "/w");
        assert_eq!(info.message_count, 1);
        assert_eq!(info.first_message, "hi");
    }

    #[test]
    fn a_non_session_file_yields_no_row() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = write(tmp.path(), "b.jsonl", "not json");
        assert!(build_session_info(&path).is_none());
    }

    #[test]
    fn listing_a_directory_filters_to_jsonl_sessions() {
        crate::session_summary_cache::clear_session_summary_cache();
        let tmp = tempfile::tempdir().expect("tempdir");
        write(tmp.path(), "a.jsonl", &session_content());
        write(tmp.path(), "b.txt", "ignored");
        let sessions = list_sessions_from_dir(&tmp.path().to_string_lossy(), None, 0, None);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, "s1");
    }

    #[test]
    fn the_text_free_listing_matches_except_for_the_transcript_text() {
        crate::session_summary_cache::clear_session_summary_cache();
        let tmp = tempfile::tempdir().expect("tempdir");
        write(tmp.path(), "a.jsonl", &session_content());
        let dir = tmp.path().to_string_lossy().into_owned();
        let full = list_sessions_from_dir(&dir, None, 0, None);
        let lean = list_sessions_from_dir_without_text(&dir);
        assert_eq!(full[0].all_messages_text, "hi");
        assert_eq!(lean[0].all_messages_text, "");
        assert_eq!(
            SessionInfo {
                all_messages_text: String::new(),
                ..full[0].clone()
            },
            lean[0]
        );
    }

    #[test]
    fn session_files_are_ordered_newest_first_across_directories() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let nested = tmp.path().join("nested");
        std::fs::create_dir(&nested).expect("nested dir");
        let base = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        for (dir, name, age) in [
            (tmp.path(), "old.jsonl", 30),
            (nested.as_path(), "newest.jsonl", 0),
            (tmp.path(), "mid.jsonl", 10),
        ] {
            let path = write(dir, name, &session_content());
            let file = std::fs::File::options()
                .write(true)
                .open(&path)
                .expect("open");
            file.set_modified(base - std::time::Duration::from_secs(age))
                .expect("set mtime");
        }
        write(tmp.path(), "ignored.txt", "x");
        let files = session_files_newest_first(&[tmp.path().to_path_buf(), nested]);
        let names: Vec<_> = files
            .iter()
            .filter_map(|file| std::path::Path::new(file).file_name()?.to_str())
            .collect();
        assert_eq!(names, ["newest.jsonl", "mid.jsonl", "old.jsonl"]);
    }

    #[test]
    fn progress_publishes_every_row_once_at_senpi_publication_points() {
        crate::session_summary_cache::clear_session_summary_cache();
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut files: Vec<String> = (0..25)
            .map(|index| write(tmp.path(), &format!("{index:02}.jsonl"), &session_content()))
            .collect();
        files.push(write(tmp.path(), "bad.jsonl", "not json"));
        let mut publications = Vec::new();
        let mut published_rows = 0;
        let sessions = list_session_files(
            &files,
            Some(&mut |loaded, total, rows: Option<Vec<SessionInfo>>| {
                assert_eq!(total, 26);
                if let Some(rows) = rows {
                    publications.push(loaded);
                    published_rows += rows.len();
                }
            }),
            0,
            files.len(),
            10,
        );
        assert_eq!(publications, [1, 10, 20, 26]);
        assert_eq!(published_rows, 25, "the non-session file yields no row");
        assert_eq!(sessions.len(), 25);
    }

    #[test]
    fn listing_a_missing_directory_is_empty() {
        assert!(list_sessions_from_dir("/definitely/not/here", None, 0, None).is_empty());
    }

    #[test]
    fn listing_persists_and_reuses_on_disk_summary_index() {
        crate::session_summary_cache::clear_session_summary_cache();
        crate::session_summary_index::forget_session_summary_index_snapshots();
        let tmp = tempfile::tempdir().expect("tempdir");
        write(
            tmp.path(),
            "2026-01-01T00-00-00Z_s1.jsonl",
            &session_content(),
        );
        let dir = tmp.path().to_string_lossy().into_owned();
        let first = list_sessions_from_dir(&dir, None, 0, None);
        assert_eq!(first.len(), 1);
        let index_path = tmp
            .path()
            .join(crate::session_summary_index::SESSION_SUMMARY_INDEX_FILE);
        assert!(
            index_path.exists(),
            "summary index should be persisted on disk"
        );

        // Cold process simulation: clear in-memory LRU and snapshots; listing must still succeed
        // with identical rows from the on-disk index.
        crate::session_summary_cache::clear_session_summary_cache();
        crate::session_summary_index::forget_session_summary_index_snapshots();
        let second = list_sessions_from_dir(&dir, None, 0, None);
        assert_eq!(second, first);
    }

    #[test]
    fn find_session_by_id_matches_exact_and_prefix_without_reading_bodies() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let a = write(
            tmp.path(),
            "2026-01-01T00-00-00Z_alpha-1234.jsonl",
            &json!({ "type": "session", "id": "alpha-1234", "cwd": "/proj/a" }).to_string(),
        );
        write(tmp.path(), "corrupt.jsonl", "not valid json");
        let dirs = [tmp.path().to_path_buf()];
        assert_eq!(
            find_session_by_id_in_dirs(&dirs, "alpha-1234", true, None),
            Some((a.clone(), "/proj/a".to_owned()))
        );
        assert_eq!(
            find_session_by_id_in_dirs(&dirs, "alpha-", false, None),
            Some((a.clone(), "/proj/a".to_owned()))
        );
        assert_eq!(
            find_session_by_id_in_dirs(&dirs, "alpha-", true, None),
            None
        );
        assert_eq!(
            find_session_by_id_in_dirs(
                &dirs,
                "alpha-1234",
                true,
                Some(&CwdFilter::own_dir("/proj/other"))
            ),
            None
        );
        assert_eq!(
            find_session_by_id_in_dirs(
                &dirs,
                "alpha-1234",
                true,
                Some(&CwdFilter::own_dir("/proj/a"))
            ),
            Some((a, "/proj/a".to_owned()))
        );
    }

    #[test]
    fn a_session_without_a_cwd_shows_only_in_the_own_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let file = write(
            tmp.path(),
            "2026-01-01T00-00-00Z_plain-1.jsonl",
            &json!({ "type": "session", "id": "plain-1" }).to_string(),
        );
        let find = |filter: &CwdFilter| {
            find_session_by_id_in_dirs(&[tmp.path().to_path_buf()], "plain-1", true, Some(filter))
        };
        assert_eq!(
            find(&CwdFilter::own_dir("/proj/a")),
            Some((file, String::new()))
        );
        assert_eq!(find(&CwdFilter::shared_dir("/proj/a")), None);
    }

    #[test]
    fn find_session_by_id_in_scopes_preserves_shared_exact_activity_and_oversized_header() {
        crate::session_summary_cache::clear_session_summary_cache();
        let tmp = tempfile::tempdir().expect("tempdir");
        let local_dir = tmp.path().join("local");
        let shared_dir = tmp.path().join("shared");
        std::fs::create_dir_all(&local_dir).expect("local dir");
        std::fs::create_dir_all(&shared_dir).expect("shared dir");

        // 1. Local prefix vs shared exact match: shared exact must win.
        write(
            &local_dir,
            "2026-01-02T00-00-00Z_abc-local.jsonl",
            &json!({ "type": "session", "id": "abc-local", "cwd": "/proj/a" }).to_string(),
        );
        let shared_exact = write(
            &shared_dir,
            "2026-01-01T00-00-00Z_abc.jsonl",
            &json!({ "type": "session", "id": "abc", "cwd": "/proj/a" }).to_string(),
        );
        let scopes = [
            SessionLookupScope {
                dir: local_dir.clone(),
                filter_cwd: None,
                is_shared: false,
            },
            SessionLookupScope {
                dir: shared_dir.clone(),
                filter_cwd: Some(CwdFilter::shared_dir("/proj/a")),
                is_shared: true,
            },
        ];
        assert_eq!(
            find_session_by_id_in_scopes(&scopes, "abc", false),
            Some((shared_exact, "/proj/a".to_owned()))
        );

        // 2. Ambiguous prefix with conflicting mtime vs last_activity_time: activity_time wins.
        let older_activity_touched = write(
            &local_dir,
            "2026-01-01T00-00-00Z_dup-old.jsonl",
            &[
                json!({ "type": "session", "id": "dup-old", "cwd": "/proj/a" }).to_string(),
                json!({ "type": "message", "message": { "role": "user", "content": "old", "timestamp": 1_000 } }).to_string(),
            ]
            .join("\n"),
        );
        let newer_activity = write(
            &local_dir,
            "2026-01-02T00-00-00Z_dup-new.jsonl",
            &[
                json!({ "type": "session", "id": "dup-new", "cwd": "/proj/a" }).to_string(),
                json!({ "type": "message", "message": { "role": "user", "content": "new", "timestamp": 9_000 } }).to_string(),
            ]
            .join("\n"),
        );
        let base = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        std::fs::File::options()
            .write(true)
            .open(&newer_activity)
            .expect("open newer")
            .set_modified(base)
            .expect("mtime newer");
        std::fs::File::options()
            .write(true)
            .open(&older_activity_touched)
            .expect("open older")
            .set_modified(base + std::time::Duration::from_secs(600))
            .expect("mtime older");
        assert_eq!(
            find_session_by_id_in_scopes(&scopes, "dup-", false),
            Some((newer_activity, "/proj/a".to_owned()))
        );

        // 3. Duplicate header ID in local and shared: local wins over shared even if shared has
        // newer activity time.
        let local_dup = write(
            &local_dir,
            "custom-name.jsonl",
            &[
                json!({ "type": "session", "id": "same-id", "cwd": "/proj/a" }).to_string(),
                json!({ "type": "message", "message": { "role": "user", "content": "local", "timestamp": 100 } }).to_string(),
            ]
            .join("\n"),
        );
        write(
            &shared_dir,
            "2026-01-05T00-00-00Z_same-id.jsonl",
            &[
                json!({ "type": "session", "id": "same-id", "cwd": "/proj/a" }).to_string(),
                json!({ "type": "message", "message": { "role": "user", "content": "shared", "timestamp": 99_999 } }).to_string(),
            ]
            .join("\n"),
        );
        assert_eq!(
            find_session_by_id_in_scopes(&scopes, "same-id", true),
            Some((local_dup, "/proj/a".to_owned()))
        );

        // 4. Valid header preceded by >1 MiB of blank lines is still discovered via streaming fallback.
        let mut padded = "\n".repeat(1_100_000);
        padded.push_str(
            &json!({ "type": "session", "id": "past-1mb-id", "cwd": "/proj/a" }).to_string(),
        );
        let past_1mb = write(
            &local_dir,
            "2026-01-06T00-00-00Z_past-1mb-id.jsonl",
            &padded,
        );
        assert_eq!(
            find_session_by_id_in_scopes(&scopes, "past-1mb-id", true),
            Some((past_1mb, "/proj/a".to_owned()))
        );
    }

    #[test]
    fn find_session_by_id_in_scopes_opens_only_files_whose_name_id_can_match() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let header =
            |id: &str| json!({ "type": "session", "id": id, "cwd": "/proj/a" }).to_string();
        let named = write(
            tmp.path(),
            "2026-01-02T03-04-05-678Z_alpha-1234.jsonl",
            &header("alpha-1234"),
        );
        // The name carries another id, so the header (which would match exactly) is never read.
        write(
            tmp.path(),
            "2026-01-02T03-04-05-679Z_other-1.jsonl",
            &header("beta-5678"),
        );
        let unnamed = write(tmp.path(), "custom-name.jsonl", &header("gamma-9"));
        let dirs = [tmp.path().to_path_buf()];
        assert_eq!(
            find_session_by_id_in_dirs(&dirs, "alpha-1234", true, None),
            Some((named.clone(), "/proj/a".to_owned()))
        );
        assert_eq!(
            find_session_by_id_in_dirs(&dirs, "alpha-", false, None),
            Some((named, "/proj/a".to_owned()))
        );
        assert_eq!(
            find_session_by_id_in_dirs(&dirs, "beta-5678", false, None),
            None
        );
        assert_eq!(
            find_session_by_id_in_dirs(&dirs, "gamma-9", true, None),
            Some((unnamed, "/proj/a".to_owned()))
        );
    }
}
