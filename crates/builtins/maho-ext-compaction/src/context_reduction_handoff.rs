//! Port of senpi's compaction `context-reduction-handoff.ts`.
use maho_ext_api::{
    AbortSource, COMPACTION_USER_ABORT_CODE, CompactOptions, CustomMessage, DeliverAs,
    ExtensionApi, ExtensionContext, ExtensionFailure, NotificationType, SendMessageOptions,
    ToolContent,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

pub const CONTEXT_REDUCTION_RESUME_TYPE: &str = "senpi.context-reduction.resume";

/// The waits before a failed handoff lets the paused task go on, which compacts again.
/// DIVERGENCE(context-reduction-handoff.ts): upstream leaves the task stopped after one failure.
const RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(2),
    Duration::from_secs(10),
    Duration::from_secs(30),
];

#[derive(Clone, Debug, PartialEq, Eq)]
struct ActiveHandoff {
    session_id: String,
    leaf: Option<String>,
}

/// Owns only the current branch's in-flight handoff, never a persisted request.
#[derive(Clone)]
pub struct ReductionHandoff {
    api: Arc<ExtensionApi>,
    custom_instructions: String,
    active: Arc<Mutex<Option<ActiveHandoff>>>,
    /// Handoffs that failed in a row.
    failures: Arc<AtomicUsize>,
    /// Counts requests, so a retry knows a later one took over.
    requests: Arc<AtomicUsize>,
}

pub fn create_reduction_handoff(
    api: Arc<ExtensionApi>,
    custom_instructions: &str,
) -> ReductionHandoff {
    ReductionHandoff {
        api,
        custom_instructions: custom_instructions.to_owned(),
        active: Arc::default(),
        failures: Arc::default(),
        requests: Arc::default(),
    }
}

impl ReductionHandoff {
    pub fn is_pending(&self) -> bool {
        self.active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    pub fn reset(&self) {
        self.requests.fetch_add(1, Ordering::SeqCst);
        self.failures.store(0, Ordering::SeqCst);
        *self.active.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// The compaction that paused the task failed: resumes the task after a wait, unless the user
    /// cancelled it. After the last retry the user is told that the task is stopped.
    fn retry(
        &self,
        context: &ExtensionContext,
        request: &ActiveHandoff,
        failure: &ExtensionFailure,
    ) {
        if failure.code.as_deref() == Some(COMPACTION_USER_ABORT_CODE) {
            self.failures.store(0, Ordering::SeqCst);
            return;
        }
        let failed = self.failures.fetch_add(1, Ordering::SeqCst);
        let Some(delay) = RETRY_DELAYS.get(failed).copied() else {
            self.failures.store(0, Ordering::SeqCst);
            context.ui.notify(
                &format!(
                    "The task is stopped: its context could not be compacted ({}). Run /compact, then send a message to go on.",
                    failure.message
                ),
                NotificationType::Error,
            );
            return;
        };
        let (handoff, context, request) = (self.clone(), context.clone(), request.clone());
        let current = self.requests.load(Ordering::SeqCst);
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            // A turn that runs, or ran into another handoff, already went on with the task.
            if handoff.requests.load(Ordering::SeqCst) == current && (context.is_idle_fn)() {
                resume(&handoff.api, &context, &request);
            }
        });
    }

    pub fn request(&self, context: &ExtensionContext) -> Result<(), ExtensionFailure> {
        let request = {
            let mut active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
            if active.is_some() {
                drop(active);
                return context.abort(Some(AbortSource::System));
            }
            let request = ActiveHandoff {
                session_id: context.session_manager.session_id().to_owned(),
                leaf: context.session_manager.get_leaf_id(),
            };
            *active = Some(request.clone());
            self.requests.fetch_add(1, Ordering::SeqCst);
            request
        };
        let on_error = {
            let (handoff, request, context) = (self.clone(), request.clone(), context.clone());
            Arc::new(move |failure: ExtensionFailure| {
                {
                    let mut active = handoff
                        .active
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    if active.as_ref() != Some(&request) {
                        return;
                    }
                    *active = None;
                }
                handoff.retry(&context, &request, &failure);
            })
        };
        let on_complete = {
            let (attempts, active, api, context) = (
                Arc::clone(&self.failures),
                Arc::clone(&self.active),
                Arc::clone(&self.api),
                context.clone(),
            );
            Arc::new(move |_: maho_ext_api::CompactionResult| {
                {
                    let mut active = active.lock().unwrap_or_else(PoisonError::into_inner);
                    if active.as_ref() != Some(&request) {
                        return;
                    }
                    *active = None;
                }
                attempts.store(0, Ordering::SeqCst);
                resume(&api, &context, &request);
            })
        };
        let result = context.compact(CompactOptions {
            custom_instructions: Some(self.custom_instructions.clone()),
            on_complete: Some(on_complete),
            on_error: Some(on_error),
        });
        if result.is_err() {
            // `compact` never reached the session, so no callback will release the latch.
            self.reset();
        }
        result
    }
}

/// Has the paused task go on, unless the session moved on or queued work does it anyway.
fn resume(api: &ExtensionApi, context: &ExtensionContext, request: &ActiveHandoff) {
    let moved = context.session_manager.session_id() != request.session_id
        || request.leaf.as_ref().is_some_and(|leaf| {
            !context
                .session_manager
                .get_branch()
                .iter()
                .any(|entry| &entry.id == leaf)
        });
    if moved {
        return;
    }
    match context.has_pending_messages() {
        Ok(true) => return,
        Ok(false) => {}
        // An unreadable context is the stale-runtime case: the session moved on and this
        // handoff no longer owns it. Say so instead of returning as if work were queued.
        Err(error) => {
            let _ = api.events.try_emit(
                "senpi.context-reduction.resume-skipped",
                &serde_json::json!({"message": error.message}),
            );
            return;
        }
    }
    // A failed follow-up must not surface as a compaction failure; the user can
    // continue manually. It is not silent, though: a runtime replaced between the
    // compaction and this call refuses the send with a stale-ctx failure, and that is
    // exactly the case where the session would otherwise look stuck for minutes.
    if let Err(error) = api.send_message(
        CustomMessage {
            custom_type: CONTEXT_REDUCTION_RESUME_TYPE.into(),
            content: vec![ToolContent::text(
                "Continue the current task using the compacted context.",
            )],
            display: false,
            details: None,
        },
        SendMessageOptions {
            trigger_turn: true,
            deliver_as: Some(DeliverAs::FollowUp),
        },
    ) {
        // The bus may be stale for the same reason the send was refused; the core
        // drains any wake parked this way once a live runtime is installed again.
        let _ = api.events.try_emit(
            "senpi.context-reduction.resume-refused",
            &serde_json::json!({"message": error.message}),
        );
    }
}
