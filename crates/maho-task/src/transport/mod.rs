//! Delegated task completion transport and wake batch limiting (`docs/cleanroom/specs/ultrawork.md` §9, GAP-5).
pub mod batch;
pub mod cap;

pub use batch::{
    ChildCompletion, DEFAULT_COMPLETION_BATCH_LIMIT, MAX_COMPLETION_BATCH_LIMIT,
    MIN_COMPLETION_BATCH_LIMIT, WakeBatchOptions, WakeBatchResult, WakeOverflowManifest,
    build_wake_batch, deliver_batch, read_overflow_manifest, send_batch,
};
pub use cap::{
    CompletionCapOptions, DEFAULT_COMPLETION_TRANSPORT_LIMIT, MAX_COMPLETION_TRANSPORT_LIMIT,
    MIN_COMPLETION_TRANSPORT_LIMIT, SettledDelivery, build_capped_result_envelope,
    cap_completion_response, count_utf16_code_units, deliver_settled, slice_utf16_bounded,
};

use crate::manager::{SettledAck, SettledAckCallback, TaskManager};
use crate::record::{StateDir, TaskRecord};
use maho_ext_api::ExtensionApi;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use tokio::sync::{oneshot, watch};

/// Where flushed batches go: the session's sender, the limits, and the manager whose records get
/// their delivered marker once the host recorded the wake (task-integration.md §5).
struct Outlet {
    sender: Arc<ExtensionApi>,
    state_dir: PathBuf,
    transport_limit: usize,
    batch_limit: usize,
    manager: Weak<TaskManager>,
}

impl Outlet {
    /// The capped completion of a settled `record` (its final answer, else its stderr tail).
    fn completion(&self, record: &TaskRecord) -> ChildCompletion {
        let state = StateDir::new(&self.state_dir);
        let disk_output = state.read_output(&record.id);
        let raw = if disk_output.trim().is_empty() {
            state.read_log_tail(&record.id, 4_000)
        } else {
            disk_output
        };
        let (envelope, mut details) =
            build_capped_result_envelope(&self.state_dir, record, &raw, self.transport_limit);
        // The transcript row shows the task's spend (task-integration.md §7.1).
        if let (Some(cost), Some(map)) = (record.cost_usd, details.as_object_mut()) {
            map.insert("cost_usd".into(), serde_json::json!(cost));
        }
        ChildCompletion::new(&record.id, record.status.as_str(), envelope).with_details(details)
    }

    fn deliver(&self, tasks: &[ChildCompletion]) -> Result<(), String> {
        let (_, receipt) = send_batch(&self.sender, &self.state_dir, self.batch_limit, tasks)
            .map_err(|error| error.to_string())?;
        let ids: Vec<String> = tasks.iter().map(|task| task.id.clone()).collect();
        let manager = self.manager.clone();
        receipt.on_settled(move |outcome| {
            if let Some(manager) = manager.upgrade() {
                match outcome {
                    Ok(()) => manager.mark_delivered(&ids),
                    Err(_) => manager.refused(ids),
                }
            }
        });
        Ok(())
    }

    fn report(&self, tasks: &[ChildCompletion], error: &str) {
        if let Some(manager) = self.manager.upgrade() {
            manager.refused(tasks.iter().map(|task| task.id.clone()));
        }
        let _ = self.sender.append_entry(
            "task_delivery_error",
            Some(serde_json::json!({
                "error": error,
                "task_ids": tasks.iter().map(|t| &t.id).collect::<Vec<_>>(),
            })),
        );
    }
}

/// Coalesces settled background results into bounded parent wake batches (§9.2).
///
/// A settle only enqueues its result and returns a receiver. The first settle with no flush
/// pending spawns ONE flush task; that task yields once, so every settle that is already runnable
/// on the same thread enqueues first (this is what makes a current-thread runtime coalesce), then
/// drains the whole queue into bounded wakes. The flush task alone signals the receivers, after
/// the batch holding their result went through `send_message` (or its failure was recorded), so a
/// waiter never wakes before its result was delivered. No timer or sleep is involved, no thread
/// blocks, and `state` is never held across an `.await` or a delivery.
///
/// While the owning session is held (task-integration.md §6) the flush waits for the release
/// instead of draining, so everything that settled during the hold goes out as one batch.
///
/// A failed or panicking delivery appends an error entry for exactly that batch; its waiters are
/// released like any other and later queued results are still delivered by the same loop.
pub struct SettledBatcher {
    state: Mutex<BatchState>,
    outlet: Mutex<Option<Arc<Outlet>>>,
    /// The owning manager's hold (`Some(sequence)` while the session is held).
    hold: watch::Receiver<Option<u64>>,
}

#[derive(Default)]
struct BatchState {
    queue: Vec<(ChildCompletion, oneshot::Sender<()>)>,
    flush_pending: bool,
}

impl SettledBatcher {
    pub(crate) fn new(hold: watch::Receiver<Option<u64>>) -> Self {
        Self {
            state: Mutex::default(),
            outlet: Mutex::default(),
            hold,
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, BatchState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn outlet(&self) -> Option<Arc<Outlet>> {
        self.outlet
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn clear_outlet(&self) {
        *self.outlet.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    fn held(&self) -> bool {
        // A dropped sender (the manager is gone) never releases: treat it as not held.
        self.hold.has_changed().is_ok() && self.hold.borrow().is_some()
    }

    /// Queues the results of the settled `records` together; one receiver per record resolves once
    /// the batch holding it was handed over (or its failure recorded).
    pub(crate) fn submit_records(self: &Arc<Self>, records: &[TaskRecord]) -> Vec<SettledAck> {
        let Some(outlet) = self.outlet() else {
            return Vec::new();
        };
        let completions = records
            .iter()
            .map(|record| outlet.completion(record))
            .collect();
        self.submit(completions)
    }

    fn submit(self: &Arc<Self>, completions: Vec<ChildCompletion>) -> Vec<SettledAck> {
        let mut wakes = Vec::with_capacity(completions.len());
        let spawn_flush = {
            let mut state = self.state();
            for completion in completions {
                let (ack, wake) = oneshot::channel();
                state.queue.push((completion, ack));
                wakes.push(wake);
            }
            !wakes.is_empty() && !std::mem::replace(&mut state.flush_pending, true)
        };
        if spawn_flush {
            self.spawn_flush();
        }
        wakes
    }

    fn spawn_flush(self: &Arc<Self>) {
        let batcher = Arc::clone(self);
        tokio::spawn(async move {
            tokio::task::yield_now().await;
            let mut hold = batcher.hold.clone();
            let _ = hold.wait_for(Option::is_none).await;
            batcher.flush();
        });
    }

    fn flush(self: &Arc<Self>) {
        let _pending = FlushPending(self);
        loop {
            if self.held() {
                // The flag stays set: the waiting flush takes the queue on release.
                self.spawn_flush();
                return;
            }
            let (items, acks): (Vec<_>, Vec<_>) = {
                let mut state = self.state();
                if state.queue.is_empty() {
                    state.flush_pending = false;
                    return;
                }
                std::mem::take(&mut state.queue).into_iter().unzip()
            };
            if let Some(outlet) = self.outlet() {
                match catch_unwind(AssertUnwindSafe(|| outlet.deliver(&items))) {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => outlet.report(&items, &error),
                    Err(_) => outlet.report(&items, "delivery panicked"),
                }
            }
            for ack in acks {
                let _ = ack.send(());
            }
        }
    }
}

/// Lets the next settle spawn a new flush when this one unwound; queued items stay queued.
struct FlushPending<'a>(&'a SettledBatcher);

impl Drop for FlushPending<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.state().flush_pending = false;
        }
    }
}

/// Wires settled background task delivery through capping and wake batch limiting. Binding again
/// (a reload's new sender) keeps the manager's batcher and its queue and only replaces the outlet.
pub fn bind_settled_batcher(
    manager: &Arc<TaskManager>,
    sender: Arc<ExtensionApi>,
    transport_limit: usize,
    batch_limit: usize,
) -> Arc<SettledBatcher> {
    let batcher = manager.settled_batcher();
    *batcher
        .outlet
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(Outlet {
        sender,
        state_dir: manager.state().root.clone(),
        transport_limit,
        batch_limit,
        manager: Arc::downgrade(manager),
    }));
    let flusher = Arc::clone(&batcher);
    let callback: SettledAckCallback = Arc::new(move |record, _fallback_text| {
        flusher
            .submit_records(std::slice::from_ref(record))
            .pop()
            // No outlet: a receiver whose sender is gone resolves at once.
            .unwrap_or_else(|| oneshot::channel::<()>().1)
    });
    manager.set_on_settled_ack(Some(callback));
    batcher
}
