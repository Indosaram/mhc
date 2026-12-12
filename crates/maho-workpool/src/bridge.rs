//! Extra worker tools (spec §6): a worker process calls a tool of the parent's live runtime
//! through request/response files under `<state dir>/workpools/calls/`.
//!
//! The worker writes `<call id>.req.json` (`{pool_id, task_id, tool, params}`); the parent's
//! [`Bridge`] executes the call when the tool is granted to that pool and writes
//! `<call id>.res.json` (`{ok, text, is_error}`). Both sides use temp-file + rename, so a reader
//! never sees a partial file. The parent checks the directory on a short interval only while it
//! owns pools that grant extra tools.
use crate::model::{PoolStatus, codes};
use crate::store::PoolStore;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// How often the parent looks for calls, and a worker for its answer.
pub const CALL_CHECK: Duration = Duration::from_millis(100);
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

/// Worker side: sends one call and waits for the answer.
pub async fn call(store: &PoolStore, request: &CallRequest) -> CallResponse {
    let dir = calls_dir(store);
    let id = uuid::Uuid::new_v4().simple().to_string();
    let sent = {
        let (dir, name, request) = (dir.clone(), format!("{id}.req.json"), request.clone());
        blocking(move || write_atomic(&dir, &name, &request)).await
    };
    if let Err(error) = sent {
        return CallResponse {
            text: format!(
                "{}: cannot reach the parent session: {error}",
                codes::TOOLS_UNAVAILABLE
            ),
            is_error: true,
        };
    }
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
        tokio::time::sleep(CALL_CHECK).await;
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

/// Reads and removes the request at `path`: the granted request, or the answer refusing it.
fn take_call(store: &PoolStore, path: &Path) -> Result<CallRequest, CallResponse> {
    let request: Option<CallRequest> = std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok());
    let _ = std::fs::remove_file(path);
    let Some(request) = request else {
        return Err(CallResponse {
            text: format!("{}: malformed tool call", codes::INVALID_INPUT),
            is_error: true,
        });
    };
    match store.load(&request.pool_id) {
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
    }
}

/// Parent side: answers the pending calls once.
pub async fn serve_once(store: &PoolStore, execute: &Executor) {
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
            let store = store.clone();
            blocking(move || Ok(take_call(&store, &path))).await
        };
        let response = match taken {
            Ok(Ok(request)) => execute(request.tool, request.params).await,
            Ok(Err(refusal)) => refusal,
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
