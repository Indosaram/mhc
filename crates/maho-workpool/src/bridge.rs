//! Extra worker tools (spec §6): a worker process calls a tool of the parent's live runtime
//! through request/response files under `<state dir>/workpools/calls/`.
//!
//! The worker writes `<call id>.req.json` (`{pool_id, task_id, tool, params}`); the parent's
//! [`Bridge`] executes the call when the tool is granted to that pool and writes
//! `<call id>.res.json` (`{ok, text, is_error}`). Both sides use temp-file + rename, so a reader
//! never sees a partial file. The parent serves the directory only while it owns pools that grant
//! extra tools; both sides wake on a change of the directory, with a check interval as fallback.
use crate::model::{PoolStatus, codes};
use crate::store::PoolStore;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime};
use tokio::sync::watch;

/// How often the parent looks for calls, and a worker for its answer, when no directory watcher
/// could be started.
pub const CALL_CHECK: Duration = Duration::from_millis(100);
/// The fallback check interval while a directory watcher wakes both sides on each change.
pub const CALL_FALLBACK: Duration = Duration::from_secs(1);
/// How often the parent re-checks which pools grant tools when no record change woke it.
pub const GRANT_RECHECK: Duration = Duration::from_secs(5);
/// How long a worker waits for the parent to answer a call.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(600);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallRequest {
    pub pool_id: String,
    pub task_id: String,
    pub tool: String,
    pub params: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallResponse {
    pub text: String,
    pub is_error: bool,
}

pub fn calls_dir(store: &PoolStore) -> PathBuf {
    store.dir().join("calls")
}

fn write_atomic(dir: &Path, name: &str, value: &impl Serialize) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".{}.tmp", uuid::Uuid::new_v4().simple()));
    let bytes = serde_json::to_vec(value).map_err(std::io::Error::other)?;
    let written = std::fs::File::create(&tmp).and_then(|mut file| {
        file.write_all(&bytes)?;
        file.sync_all()
    });
    written
        .and_then(|()| std::fs::rename(&tmp, dir.join(name)))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })
}

/// Runs blocking file work (reads, renames, `sync_all`) off the async threads.
// PERF-DIVERGENCE(docs/cleanroom/specs/workpool.md §6): the bridge's file reads, directory scans
// and fsyncs run inline in the async call and serve loops; this port runs the same file
// operations on tokio's blocking pool so they no longer stall a current-thread runtime.
pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> std::io::Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .unwrap_or_else(|error| Err(std::io::Error::other(error)))
}

/// Wakes a waiter as soon as a directory changes instead of at its next check.
// PERF-DIVERGENCE(docs/cleanroom/specs/workpool.md §6): the parent looks for calls and a worker for
// its answer every 100 ms; this port also wakes both on a file-system event in the directory, keeping
// a 1 s check as the fallback (100 ms when no watcher can be started).
pub(crate) struct DirWake {
    changes: watch::Receiver<u64>,
    watcher: Option<notify::RecommendedWatcher>,
}

impl std::fmt::Debug for DirWake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DirWake")
            .field("watching", &self.watcher.is_some())
            .finish_non_exhaustive()
    }
}

impl DirWake {
    /// Watches `dir` (an existing directory, not its subdirectories). Reads never wake; removals
    /// wake only when `removals` is set.
    pub(crate) fn watch(dir: &Path, removals: bool) -> Self {
        use notify::Watcher;
        let (changed, changes) = watch::channel(0_u64);
        let watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
            if matches!(&event, Ok(event) if event.kind.is_access() || (!removals && event.kind.is_remove()))
            {
                return;
            }
            changed.send_modify(|n| *n = n.wrapping_add(1));
        })
        .and_then(|mut watcher| {
            watcher.watch(dir, notify::RecursiveMode::NonRecursive)?;
            Ok(watcher)
        })
        .ok();
        Self { changes, watcher }
    }

    pub(crate) fn is_watching(&self) -> bool {
        self.watcher.is_some()
    }

    /// A receiver that reports the changes after this call; take it before checking the directory.
    pub(crate) fn subscribe(&self) -> watch::Receiver<u64> {
        let mut seen = self.changes.clone();
        seen.mark_unchanged();
        seen
    }

    /// Waits until the directory changed since `seen` last returned, or the fallback interval.
    pub(crate) async fn wait(&self, seen: &mut watch::Receiver<u64>) {
        if !self.is_watching() {
            tokio::time::sleep(CALL_CHECK).await;
            return;
        }
        if let Ok(Err(_)) = tokio::time::timeout(CALL_FALLBACK, seen.changed()).await {
            // The watcher stopped reporting: fall back to the plain check interval.
            tokio::time::sleep(CALL_CHECK).await;
        }
    }
}

/// The wake of a worker's calls directory, shared by all its calls (one watcher per directory).
fn answer_wake(dir: &Path) -> Arc<DirWake> {
    static WAKES: OnceLock<Mutex<HashMap<PathBuf, std::sync::Weak<DirWake>>>> = OnceLock::new();
    let mut wakes = WAKES
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(wake) = wakes.get(dir).and_then(std::sync::Weak::upgrade) {
        return wake;
    }
    wakes.retain(|_, weak| weak.strong_count() > 0);
    let wake = Arc::new(DirWake::watch(dir, false));
    if wake.is_watching() {
        wakes.insert(dir.to_path_buf(), Arc::downgrade(&wake));
    }
    wake
}

/// Worker side: sends one call and waits for the answer.
pub async fn call(store: &PoolStore, request: &CallRequest) -> CallResponse {
    let dir = calls_dir(store);
    let id = uuid::Uuid::new_v4().simple().to_string();
    let sent = {
        let (dir, name, request) = (dir.clone(), format!("{id}.req.json"), request.clone());
        blocking(move || {
            std::fs::create_dir_all(&dir)?;
            // Watching starts before the request exists, so the answer's arrival cannot be missed.
            let wake = answer_wake(&dir);
            let seen = wake.subscribe();
            write_atomic(&dir, &name, &request).map(|()| (wake, seen))
        })
        .await
    };
    let (wake, mut seen) = match sent {
        Ok(sent) => sent,
        Err(error) => {
            return CallResponse {
                text: format!(
                    "{}: cannot reach the parent session: {error}",
                    codes::TOOLS_UNAVAILABLE
                ),
                is_error: true,
            };
        }
    };
    let response_path = dir.join(format!("{id}.res.json"));
    let deadline = tokio::time::Instant::now() + CALL_TIMEOUT;
    while tokio::time::Instant::now() < deadline {
        let path = response_path.clone();
        let answer = blocking(move || {
            let bytes = std::fs::read(&path)?;
            let _ = std::fs::remove_file(&path);
            Ok(bytes)
        })
        .await;
        if let Ok(bytes) = answer {
            return serde_json::from_slice(&bytes).unwrap_or_else(|error| CallResponse {
                text: format!(
                    "{}: unreadable answer from the parent session: {error}",
                    codes::TOOLS_UNAVAILABLE
                ),
                is_error: true,
            });
        }
        wake.wait(&mut seen).await;
    }
    let request_path = dir.join(format!("{id}.req.json"));
    let _ = blocking(move || std::fs::remove_file(&request_path)).await;
    CallResponse {
        text: format!(
            "{}: the parent session did not answer",
            codes::TOOLS_UNAVAILABLE
        ),
        is_error: true,
    }
}

/// Executes a granted tool in the parent runtime.
pub type Executor =
    std::sync::Arc<dyn Fn(String, Value) -> crate::host::BoxFuture<CallResponse> + Send + Sync>;

/// The pending request files of `dir`.
fn pending_calls(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    Ok(std::fs::read_dir(dir)?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".req.json") && !n.starts_with('.'))
        })
        .collect())
}

/// Takes the request at `path`: the granted request, or the answer refusing it. `None` leaves it to
/// the session that owns its pool, or to the server that took it first.
fn take_call(
    store: &PoolStore,
    session: &str,
    path: &Path,
) -> Option<Result<CallRequest, CallResponse>> {
    let request: Option<CallRequest> = std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok());
    let loaded = request.as_ref().map(|r| store.load(&r.pool_id));
    if let Some(Ok(Some(record))) = &loaded
        && record.parent_session != session
    {
        return None;
    }
    // Removing the request claims it, so two servers on one store never run a call twice.
    std::fs::remove_file(path).ok()?;
    let (Some(request), Some(loaded)) = (request, loaded) else {
        return Some(Err(CallResponse {
            text: format!("{}: malformed tool call", codes::INVALID_INPUT),
            is_error: true,
        }));
    };
    Some(match loaded {
        Ok(Some(record))
            if record.status != PoolStatus::Cancelled
                && record.tools.contains(&request.tool)
                && record.worker(&request.task_id).is_some() =>
        {
            Ok(request)
        }
        Ok(_) => Err(CallResponse {
            text: format!(
                "{}: this tool is not granted to this worker",
                codes::POLICY_DENIED
            ),
            is_error: true,
        }),
        Err(error) => Err(CallResponse {
            text: error.to_string(),
            is_error: true,
        }),
    })
}

/// Parent side: waits for a call or a pool record change, at most the fallback interval; returns
/// whether the records changed.
pub(crate) async fn wait_for_work(
    calls: &DirWake,
    calls_seen: &mut watch::Receiver<u64>,
    records: &DirWake,
    records_seen: &mut watch::Receiver<u64>,
) -> bool {
    if !calls.is_watching() || !records.is_watching() {
        tokio::time::sleep(CALL_CHECK).await;
        let changed = records.is_watching() && records_seen.has_changed().unwrap_or(false);
        records_seen.mark_unchanged();
        return changed;
    }
    tokio::select! {
        Ok(()) = calls_seen.changed() => false,
        Ok(()) = records_seen.changed() => true,
        () = tokio::time::sleep(CALL_FALLBACK) => false,
    }
}

/// Parent side: answers the pending calls of `session`'s pools once.
pub async fn serve_once(store: &PoolStore, session: &str, execute: &Executor) {
    let dir = calls_dir(store);
    let listed = {
        let dir = dir.clone();
        blocking(move || pending_calls(&dir)).await
    };
    let Ok(pending) = listed else {
        return;
    };
    for path in pending {
        let Some(id) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".req.json"))
            .map(str::to_owned)
        else {
            continue;
        };
        let taken = {
            let (store, session) = (store.clone(), session.to_owned());
            blocking(move || Ok(take_call(&store, &session, &path))).await
        };
        let response = match taken {
            Ok(None) => continue,
            Ok(Some(Ok(request))) => execute(request.tool, request.params).await,
            Ok(Some(Err(refusal))) => refusal,
            Err(error) => CallResponse {
                text: error.to_string(),
                is_error: true,
            },
        };
        let written = {
            let (dir, name) = (dir.clone(), format!("{id}.res.json"));
            blocking(move || write_atomic(&dir, &name, &response)).await
        };
        if let Err(error) = written {
            maho_ext_api::diagnostic(&format!(
                "workpool: cannot answer a worker tool call: {error}"
            ));
        }
    }
}

/// A record modified this recently is re-read even when its modification time and length match
/// the cached ones, since a rewrite within the file system's timestamp granularity keeps both.
const SETTLED: Duration = Duration::from_secs(3);

/// Whether any pool grants extra tools and is not cancelled, re-reading only changed records.
// PERF-DIVERGENCE(docs/cleanroom/specs/workpool.md §6): every check re-reads and parses every pool
// record ever kept; this port caches each record's answer under its modification time and length
// and re-reads only records whose stamp changed or that were written in the last few seconds.
#[derive(Debug, Default)]
pub(crate) struct GrantScan {
    /// Per pool id: the record's modification time, length, and whether it grants tools.
    seen: HashMap<String, (SystemTime, u64, bool)>,
}

impl GrantScan {
    pub(crate) fn has_granting_pools(&mut self, store: &PoolStore) -> bool {
        let mut seen = HashMap::new();
        let mut any = false;
        for id in store.ids() {
            // The stamp is taken before the read, so a rewrite in between only changes the next
            // stamp and the record is read again then.
            let now = SystemTime::now();
            let stamp = std::fs::metadata(store.record_path(&id))
                .ok()
                .and_then(|meta| Some((meta.modified().ok()?, meta.len())));
            let cached = stamp.and_then(|(modified, len)| {
                let &(m, l, granting) = self.seen.get(&id)?;
                (m == modified && l == len).then_some(granting)
            });
            let granting = cached.unwrap_or_else(|| {
                store.load(&id).is_ok_and(|record| {
                    record.is_some_and(|record| {
                        record.status != PoolStatus::Cancelled && !record.tools.is_empty()
                    })
                })
            });
            if let Some((modified, len)) = stamp
                && now.duration_since(modified).is_ok_and(|age| age >= SETTLED)
            {
                seen.insert(id, (modified, len, granting));
            }
            any |= granting;
        }
        self.seen = seen;
        any
    }
}

#[cfg(test)]
mod leak_tests {
    use super::*;

    #[test]
    fn answer_wake_uses_weak_cache_and_releases_watcher() {
        let dir = tempfile::tempdir().expect("dir");
        let wake = answer_wake(dir.path());
        let weak = Arc::downgrade(&wake);
        assert_eq!(weak.strong_count(), 1);
        drop(wake);
        assert_eq!(weak.strong_count(), 0);
    }
}
