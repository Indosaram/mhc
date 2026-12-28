//! The monitor output of one session that the model does not have yet, kept on disk: what the notifier
//! still has queued and the wakes the session has not recorded. A process that dies leaves the file, and
//! the next start of the session sends its lines. DIVERGENCE(monitor-notify.ts): upstream keeps them in
//! memory only and loses them with the process.
use crate::monitor_notify::MonitorBacklog;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, Weak};

/// The files open in this process, so a reload goes on with the wakes still outstanding in its file.
static OPEN: Mutex<Option<HashMap<PathBuf, Weak<BacklogFile>>>> = Mutex::new(None);
/// How far two readings of one process's start time may differ.
const START_TOLERANCE_MS: f64 = 2_000.0;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Contents {
    pid: u32,
    #[serde(default)]
    started_at_ms: Option<f64>,
    /// The wakes the session has not recorded, then what was queued.
    batches: Vec<MonitorBacklog>,
}
impl Contents {
    /// Whether another live process still writes the file.
    fn owned_elsewhere(&self) -> bool {
        if self.pid == std::process::id() || !crate::orphan_reaper::is_process_alive(self.pid) {
            return false;
        }
        let now = crate::manifest_lease::read_process_start_ms(f64::from(self.pid));
        match (self.started_at_ms, now) {
            (Some(recorded), Some(now)) => (recorded - now).abs() <= START_TOLERANCE_MS,
            _ => true,
        }
    }
}

pub struct BacklogFile {
    path: PathBuf,
    started_at_ms: Option<f64>,
    state: Mutex<State>,
}
#[derive(Default)]
struct State {
    queued: MonitorBacklog,
    sent: BTreeMap<u64, MonitorBacklog>,
    next_wake: u64,
    /// What the file holds; empty when there is none.
    written: String,
    failed: bool,
}

impl BacklogFile {
    /// The file of session `encoded` in `terminal_dir`; nothing is created before there is a line to
    /// keep. `None` while another live process has the session open.
    pub fn open(terminal_dir: &Path, encoded: &str) -> Option<Arc<Self>> {
        // Not `.json`: the sweep of the directory reads those as manifests.
        let path = terminal_dir.join(format!("{encoded}.lines"));
        let mut open = OPEN.lock().unwrap_or_else(PoisonError::into_inner);
        let open = open.get_or_insert_with(HashMap::new);
        open.retain(|_, file| file.strong_count() > 0);
        if let Some(file) = open.get(&path).and_then(Weak::upgrade) {
            return Some(file);
        }
        let mut state = State::default();
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                match serde_json::from_str::<Contents>(&text) {
                    Ok(contents) if contents.owned_elsewhere() => return None,
                    Ok(contents) => {
                        for batch in contents.batches {
                            state.queued.append(batch);
                        }
                    }
                    Err(error) => maho_ext_api::diagnostic(&format!(
                        "monitor lines kept in {} cannot be read: {error}",
                        path.display()
                    )),
                }
                state.written = text;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => maho_ext_api::diagnostic(&format!(
                "monitor lines kept in {} cannot be read: {error}",
                path.display()
            )),
        }
        let file = Arc::new(Self {
            path: path.clone(),
            started_at_ms: crate::manifest_lease::read_process_start_ms(f64::from(
                std::process::id(),
            )),
            state: Mutex::new(state),
        });
        open.insert(path, Arc::downgrade(&file));
        Some(file)
    }

    /// The lines an earlier notifier of the session left queued.
    pub fn queued(&self) -> MonitorBacklog {
        self.lock().queued.clone()
    }

    /// Records what the notifier has queued now.
    pub(crate) fn keep(&self, queued: MonitorBacklog) {
        let mut state = self.lock();
        state.queued = queued;
        self.write(&mut state);
    }

    /// Keeps `wake`, which leaves the queue, until [Self::recorded]. Like [Self::taken_back] it is
    /// written with the next [Self::keep]: until then the file still has the lines as queued.
    pub(crate) fn sent(&self, wake: MonitorBacklog) -> u64 {
        let mut state = self.lock();
        let id = state.next_wake;
        state.next_wake += 1;
        state.sent.insert(id, wake);
        id
    }

    /// Wake `id` went back into the queue.
    pub(crate) fn taken_back(&self, id: u64) {
        self.lock().sent.remove(&id);
    }

    /// The session has wake `id` on record.
    pub(crate) fn recorded(&self, id: u64) {
        let mut state = self.lock();
        if state.sent.remove(&id).is_some() {
            self.write(&mut state);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self, state: &mut State) {
        let batches: Vec<MonitorBacklog> = state
            .sent
            .values()
            .chain([&state.queued])
            .filter(|batch| !batch.is_empty())
            .cloned()
            .collect();
        let text = if batches.is_empty() {
            String::new()
        } else {
            serde_json::json!(Contents {
                pid: std::process::id(),
                started_at_ms: self.started_at_ms,
                batches,
            })
            .to_string()
        };
        if text == state.written {
            return;
        }
        match self.replace(&text) {
            Ok(()) => {
                state.written = text;
                state.failed = false;
            }
            Err(error) => {
                if !std::mem::replace(&mut state.failed, true) {
                    maho_ext_api::diagnostic(&format!(
                        "monitor lines cannot be kept in {}, a crash would lose them: {error}",
                        self.path.display()
                    ));
                }
            }
        }
    }

    fn replace(&self, text: &str) -> std::io::Result<()> {
        if text.is_empty() {
            return match std::fs::remove_file(&self.path) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            };
        }
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        maho_support::replace_file(&self.path, text.as_bytes(), Some(0o600))
    }
}
