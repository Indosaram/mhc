//! The eval handle host (`docs/cleanroom/specs/delegation-defaults.md` §2.3): lets an eval cell
//! watch, wait for, message, cancel and read delegated tasks through handles
//! `{kind: agent, id, run_epoch}`. Handles of other kinds (workpools) are forwarded to the
//! [`TaskAddon`](crate::TaskAddon) that claims them; the helpers here ([`Revisions`],
//! [`watch_changes`], [`slice_output`], [`failure`]) are shared with those hosts.
use crate::control;
use crate::extension::TaskScope;
use crate::manager::{TaskManager, unique_listener_key};
use crate::record::{TaskRecord, TaskStatus};
use maho_ext_api::{
    EvalHandleCallContext, EvalHandleCancelReceipt, EvalHandleError, EvalHandleHost,
    EvalHandleKind, EvalHandleOutcome, EvalHandleOutputRequest, EvalHandleOutputSnapshot,
    EvalHandlePhase, EvalHandleRef, EvalHandleSnapshot, EvalHandleUpdateStream, EvalHandleWatch,
    ExtensionFailure, ExtensionFuture, SharedEvalHandleHost,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

/// Machine codes of eval handle failures (interface facts; the eval kernel shows them as
/// `<code>: <message>`).
pub mod codes {
    pub const STALE: &str = "eval_handle_stale";
    pub const FORBIDDEN: &str = "eval_handle_forbidden";
    pub const UNSUPPORTED: &str = "eval_handle_operation_unsupported";
    pub const LOST: &str = "eval_handle_lost";
    pub const CANCELLED: &str = "eval_handle_cancelled";
    pub const AGENT_FAILED: &str = "eval_agent_failed";
    pub const POOL_OPEN: &str = "eval_pool_open";
    pub const WORKPOOL_FAILED: &str = "eval_workpool_failed";
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub fn failure(code: &str, message: impl Into<String>) -> ExtensionFailure {
    let mut failure = ExtensionFailure::new(message);
    failure.code = Some(code.to_owned());
    failure
}

pub fn rejected(
    reference: EvalHandleRef,
    code: &str,
    message: impl Into<String>,
    details: Option<Value>,
) -> EvalHandleOutcome {
    EvalHandleOutcome::Rejected {
        reference,
        error: EvalHandleError {
            code: code.to_owned(),
            message: message.into(),
            details,
        },
    }
}

/// Per-ref snapshot revisions of one host: a ref's first snapshot is revision 1, and the
/// revision grows by one each time its phase or host status changes. Never decreases.
#[derive(Default)]
pub struct Revisions(Mutex<HashMap<EvalHandleRef, (EvalHandlePhase, String, i64)>>);

impl Revisions {
    pub fn snapshot(
        &self,
        reference: &EvalHandleRef,
        phase: EvalHandlePhase,
        host_status: String,
    ) -> EvalHandleSnapshot {
        let mut seen = lock(&self.0);
        let revision = match seen.get(reference) {
            Some((last_phase, last_status, revision))
                if *last_phase == phase && *last_status == host_status =>
            {
                *revision
            }
            Some((_, _, revision)) => revision + 1,
            None => 1,
        };
        seen.insert(reference.clone(), (phase, host_status.clone(), revision));
        EvalHandleSnapshot {
            reference: reference.clone(),
            phase,
            host_status,
            revision,
        }
    }
}

/// The end of a watch, run once: by `close` or when its update stream is dropped, whichever comes
/// first (a cell killed mid-`wait()` drops the stream without closing it).
struct WatchEnd(Mutex<Option<Box<dyn FnOnce() + Send>>>);

impl WatchEnd {
    fn run(&self) {
        let end = lock(&self.0).take();
        if let Some(end) = end {
            end();
        }
    }
}

struct ChannelUpdates {
    receiver: tokio::sync::mpsc::UnboundedReceiver<EvalHandleSnapshot>,
    end: Arc<WatchEnd>,
}

impl Drop for ChannelUpdates {
    fn drop(&mut self) {
        self.end.run();
    }
}

impl EvalHandleUpdateStream for ChannelUpdates {
    fn poll_next(
        mut self: Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<EvalHandleSnapshot>> {
        self.receiver.poll_recv(context)
    }
}

/// A watch over `references` driven by `changes`: each notification re-reads every watched ref
/// through `snapshot` and yields those whose revision grew. `changes` must be subscribed before
/// `initial` was read so no change between the two is missed. `snapshot` returning `None` skips
/// the ref for that notification. `close` or dropping the stream ends the watcher and runs
/// `on_close` once (e.g. to remove the listener that feeds `changes`).
pub fn watch_changes<E: Clone + Send + 'static>(
    references: &[EvalHandleRef],
    initial: Vec<EvalHandleSnapshot>,
    mut changes: tokio::sync::broadcast::Receiver<E>,
    snapshot: impl Fn(&EvalHandleRef) -> Option<EvalHandleSnapshot> + Send + 'static,
    on_close: impl FnOnce() + Send + 'static,
) -> EvalHandleWatch {
    let mut unique: Vec<EvalHandleRef> = Vec::new();
    for reference in references {
        if !unique.contains(reference) {
            unique.push(reference.clone());
        }
    }
    let mut last: HashMap<EvalHandleRef, i64> = initial
        .iter()
        .map(|snapshot| (snapshot.reference.clone(), snapshot.revision))
        .collect();
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        loop {
            match changes.recv().await {
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            }
            for reference in &unique {
                let Some(snapshot) = snapshot(reference) else {
                    continue;
                };
                if last
                    .get(reference)
                    .is_some_and(|revision| snapshot.revision <= *revision)
                {
                    continue;
                }
                last.insert(reference.clone(), snapshot.revision);
                if sender.send(snapshot).is_err() {
                    return;
                }
            }
        }
    });
    let abort = task.abort_handle();
    let finish: Box<dyn FnOnce() + Send> = Box::new(move || {
        abort.abort();
        on_close();
    });
    let end = Arc::new(WatchEnd(Mutex::new(Some(finish))));
    let closer = Arc::clone(&end);
    EvalHandleWatch {
        initial,
        updates: Box::pin(ChannelUpdates { receiver, end }),
        close: Arc::new(move || closer.run()),
    }
}

/// `text` split into lines and sliced as `request` asks: `tail` = the last `limit` lines
/// (default 20), else `limit` lines (default all) from line `offset` (0-based, default 0).
pub fn slice_output(
    reference: EvalHandleRef,
    text: &str,
    request: EvalHandleOutputRequest,
) -> EvalHandleOutputSnapshot {
    let lines: Vec<&str> = if text.is_empty() {
        Vec::new()
    } else {
        text.split('\n').collect()
    };
    let total = lines.len();
    let start = if request.tail {
        total.saturating_sub(request.limit.unwrap_or(20))
    } else {
        request.offset.unwrap_or(0).min(total)
    };
    let end = if request.tail {
        total
    } else {
        start
            .saturating_add(request.limit.unwrap_or(total))
            .min(total)
    };
    EvalHandleOutputSnapshot {
        reference,
        text: lines[start..end].join("\n"),
        offset: start,
        total,
        truncated: end - start < total,
    }
}

struct Merged(Vec<Pin<Box<dyn EvalHandleUpdateStream>>>);

impl EvalHandleUpdateStream for Merged {
    fn poll_next(
        mut self: Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<EvalHandleSnapshot>> {
        let mut index = 0;
        while index < self.0.len() {
            match self.0[index].as_mut().poll_next(context) {
                std::task::Poll::Ready(Some(snapshot)) => {
                    return std::task::Poll::Ready(Some(snapshot));
                }
                std::task::Poll::Ready(None) => {
                    drop(self.0.remove(index));
                }
                std::task::Poll::Pending => index += 1,
            }
        }
        if self.0.is_empty() {
            std::task::Poll::Ready(None)
        } else {
            std::task::Poll::Pending
        }
    }
}

/// Where an agent ref stands against its task record.
enum Fenced {
    /// No record, or an epoch newer than the record's runs.
    Missing,
    /// A newer run of the task exists.
    Superseded(TaskRecord),
    Current(TaskRecord),
}

fn agent_phase(status: TaskStatus) -> EvalHandlePhase {
    match status {
        TaskStatus::Queued | TaskStatus::Running => EvalHandlePhase::Pending,
        TaskStatus::Completed => EvalHandlePhase::Succeeded,
        TaskStatus::Failed => EvalHandlePhase::Failed,
        TaskStatus::Cancelled => EvalHandlePhase::Cancelled,
        TaskStatus::Interrupted => EvalHandlePhase::Lost,
    }
}

/// The host one session's task extension provides (see the module docs).
pub struct TaskEvalHandles {
    scope: TaskScope,
    revisions: Arc<Revisions>,
}

impl TaskEvalHandles {
    pub(crate) fn new(scope: TaskScope) -> Self {
        Self {
            scope,
            revisions: Arc::default(),
        }
    }

    fn manager(&self, context: &EvalHandleCallContext) -> Arc<TaskManager> {
        self.scope.for_session(&context.owner_session_id).manager()
    }

    fn addon_host(
        &self,
        kind: EvalHandleKind,
        context: &EvalHandleCallContext,
    ) -> Result<SharedEvalHandleHost, ExtensionFailure> {
        let scope = self.scope.for_session(&context.owner_session_id);
        scope
            .addons()
            .iter()
            .find_map(|addon| addon.eval_handles(kind, &scope))
            .ok_or_else(|| {
                failure(
                    codes::UNSUPPORTED,
                    format!("no host serves {kind:?} handles in this session"),
                )
            })
    }

    fn fence(
        manager: &TaskManager,
        reference: &EvalHandleRef,
        owner: &str,
    ) -> Result<Fenced, ExtensionFailure> {
        let Some(record) = control::resolve(manager, &reference.id) else {
            return Ok(Fenced::Missing);
        };
        if record
            .owner_session
            .as_deref()
            .is_some_and(|session| session != owner)
        {
            return Err(failure(
                codes::FORBIDDEN,
                format!("agent handle {} belongs to another session", reference.id),
            ));
        }
        let runs = i64::from(record.runs);
        Ok(if reference.run_epoch < runs {
            Fenced::Superseded(record)
        } else if reference.run_epoch > runs {
            Fenced::Missing
        } else {
            Fenced::Current(record)
        })
    }

    fn agent_snapshot(
        revisions: &Revisions,
        manager: &TaskManager,
        reference: &EvalHandleRef,
        owner: &str,
    ) -> Result<EvalHandleSnapshot, ExtensionFailure> {
        let (phase, status) = match Self::fence(manager, reference, owner)? {
            Fenced::Missing => (EvalHandlePhase::Lost, "missing".to_owned()),
            Fenced::Superseded(_) => (EvalHandlePhase::Lost, "superseded".to_owned()),
            Fenced::Current(record) => (
                agent_phase(record.status),
                record.status.as_str().to_owned(),
            ),
        };
        Ok(revisions.snapshot(reference, phase, status))
    }

    /// The current record of an operation that needs one (`send`, `cancel`, `output`).
    fn current(
        manager: &TaskManager,
        reference: &EvalHandleRef,
        owner: &str,
    ) -> Result<TaskRecord, ExtensionFailure> {
        match Self::fence(manager, reference, owner)? {
            Fenced::Current(record) => Ok(record),
            Fenced::Superseded(record) => Err(failure(
                codes::STALE,
                format!(
                    "agent handle {}@{} is stale: the task is on run {}",
                    reference.id, reference.run_epoch, record.runs
                ),
            )),
            Fenced::Missing => Err(failure(
                codes::LOST,
                format!(
                    "no task run {}@{} in this session",
                    reference.id, reference.run_epoch
                ),
            )),
        }
    }

    fn agent_watch(
        &self,
        references: &[EvalHandleRef],
        context: &EvalHandleCallContext,
    ) -> Result<EvalHandleWatch, ExtensionFailure> {
        let manager = self.manager(context);
        let owner = context.owner_session_id.clone();
        // Listen before the first snapshot so no change between the two is missed; the listener
        // lives until the watch is closed.
        let (sender, changes) = tokio::sync::broadcast::channel::<String>(256);
        let key = unique_listener_key("eval-watch");
        manager.set_change_listener(
            &key,
            Some(Arc::new(move |record: &TaskRecord| {
                // No receiver left only means the watch already ended.
                let _ = sender.send(record.id.clone());
            })),
        );
        let initial = match references
            .iter()
            .map(|reference| Self::agent_snapshot(&self.revisions, &manager, reference, &owner))
            .collect::<Result<Vec<_>, _>>()
        {
            Ok(initial) => initial,
            Err(error) => {
                manager.set_change_listener(&key, None);
                return Err(error);
            }
        };
        let revisions = Arc::clone(&self.revisions);
        let listening = Arc::clone(&manager);
        Ok(watch_changes(
            references,
            initial,
            changes,
            move |reference| Self::agent_snapshot(&revisions, &manager, reference, &owner).ok(),
            move || listening.set_change_listener(&key, None),
        ))
    }

    fn agent_result(
        &self,
        reference: EvalHandleRef,
        context: &EvalHandleCallContext,
    ) -> Result<EvalHandleOutcome, ExtensionFailure> {
        let manager = self.manager(context);
        let record = match Self::fence(&manager, &reference, &context.owner_session_id)? {
            Fenced::Missing => {
                let message = format!("task {} has no run {}", reference.id, reference.run_epoch);
                return Ok(rejected(reference, codes::LOST, message, None));
            }
            Fenced::Superseded(record) => {
                let message = format!(
                    "task {} moved on to run {}; this handle is for run {}",
                    record.id, record.runs, reference.run_epoch
                );
                return Ok(rejected(reference, codes::STALE, message, None));
            }
            Fenced::Current(record) => record,
        };
        let details = json!({"task_id": record.id, "run_epoch": record.runs,
            "status": record.status.as_str()});
        let message = record
            .error
            .clone()
            .filter(|error| !error.trim().is_empty())
            .unwrap_or_else(|| record.status.as_str().to_owned());
        Ok(match record.status {
            TaskStatus::Completed => EvalHandleOutcome::Fulfilled {
                reference,
                value: Value::String(manager.state().read_output(&record.id)),
            },
            TaskStatus::Failed => rejected(reference, codes::AGENT_FAILED, message, Some(details)),
            TaskStatus::Cancelled => rejected(reference, codes::CANCELLED, message, Some(details)),
            TaskStatus::Interrupted => rejected(reference, codes::LOST, message, Some(details)),
            TaskStatus::Queued | TaskStatus::Running => {
                return Err(ExtensionFailure::new(format!(
                    "task {} is still {}; wait() for it before asking for its result",
                    record.id,
                    record.status.as_str()
                )));
            }
        })
    }

    async fn agent_send(
        &self,
        reference: EvalHandleRef,
        message: String,
        context: &EvalHandleCallContext,
    ) -> Result<EvalHandleSnapshot, ExtensionFailure> {
        let scope = self.scope.for_session(&context.owner_session_id);
        let manager = scope.manager();
        let record = Self::current(&manager, &reference, &context.owner_session_id)?;
        let outcome = control::send(&manager, &scope.caller(), &record.id, &message, false);
        if !matches!(outcome.kind, "steered" | "queued" | "revived") {
            return Err(ExtensionFailure::new(outcome.text));
        }
        // A message that starts a continuation run moves the handle to that run.
        let reference = match outcome.details.get("run_epoch").and_then(Value::as_i64) {
            Some(epoch) if outcome.kind == "revived" => EvalHandleRef {
                run_epoch: epoch,
                ..reference
            },
            _ => reference,
        };
        Self::agent_snapshot(
            &self.revisions,
            &manager,
            &reference,
            &context.owner_session_id,
        )
    }

    async fn agent_cancel(
        &self,
        reference: EvalHandleRef,
        context: &EvalHandleCallContext,
    ) -> Result<EvalHandleCancelReceipt, ExtensionFailure> {
        let scope = self.scope.for_session(&context.owner_session_id);
        let manager = scope.manager();
        let record = Self::current(&manager, &reference, &context.owner_session_id)?;
        let cancelled = if record.status.is_active() {
            control::cancel(&manager, &scope.caller(), &record.id, None)
                .await
                .kind
                == "cancelled"
        } else {
            false
        };
        let phase = manager
            .get(&record.id)
            .map_or(EvalHandlePhase::Lost, |record| agent_phase(record.status));
        Ok(EvalHandleCancelReceipt {
            reference,
            cancelled,
            phase,
        })
    }

    fn agent_output(
        &self,
        reference: EvalHandleRef,
        request: EvalHandleOutputRequest,
        context: &EvalHandleCallContext,
    ) -> Result<EvalHandleOutputSnapshot, ExtensionFailure> {
        let manager = self.manager(context);
        let record = Self::current(&manager, &reference, &context.owner_session_id)?;
        let text = manager.run_transcript(&record).join("\n");
        Ok(slice_output(reference, &text, request))
    }

    async fn watch_all(
        &self,
        references: Vec<EvalHandleRef>,
        context: EvalHandleCallContext,
    ) -> Result<EvalHandleWatch, ExtensionFailure> {
        let mut by_kind: Vec<(EvalHandleKind, Vec<EvalHandleRef>)> = Vec::new();
        for reference in &references {
            match by_kind.iter_mut().find(|(kind, _)| *kind == reference.kind) {
                Some((_, group)) => group.push(reference.clone()),
                None => by_kind.push((reference.kind, vec![reference.clone()])),
            }
        }
        let mut initial = Vec::new();
        let mut streams = Vec::new();
        let mut closers: Vec<Arc<dyn Fn() + Send + Sync>> = Vec::new();
        for (kind, group) in by_kind {
            let watch = match kind {
                EvalHandleKind::Agent => self.agent_watch(&group, &context),
                EvalHandleKind::Workpool => match self.addon_host(kind, &context) {
                    Ok(host) => host.watch(group, context.clone()).await,
                    Err(error) => Err(error),
                },
                EvalHandleKind::Completion => Err(failure(
                    codes::UNSUPPORTED,
                    "completion handles are served by the eval kernel",
                )),
            };
            match watch {
                Ok(watch) => {
                    initial.extend(watch.initial);
                    streams.push(watch.updates);
                    closers.push(watch.close);
                }
                Err(error) => {
                    for close in &closers {
                        close();
                    }
                    return Err(error);
                }
            }
        }
        let initial = references
            .iter()
            .filter_map(|reference| {
                initial
                    .iter()
                    .find(|snapshot| snapshot.reference == *reference)
                    .cloned()
            })
            .collect();
        Ok(EvalHandleWatch {
            initial,
            updates: Box::pin(Merged(streams)),
            close: Arc::new(move || {
                for close in &closers {
                    close();
                }
            }),
        })
    }
}

impl EvalHandleHost for TaskEvalHandles {
    fn watch<'a>(
        &'a self,
        references: Vec<EvalHandleRef>,
        context: EvalHandleCallContext,
    ) -> ExtensionFuture<'a, EvalHandleWatch> {
        Box::pin(self.watch_all(references, context))
    }

    fn result<'a>(
        &'a self,
        reference: EvalHandleRef,
        context: EvalHandleCallContext,
    ) -> ExtensionFuture<'a, EvalHandleOutcome> {
        Box::pin(async move {
            match reference.kind {
                EvalHandleKind::Agent => self.agent_result(reference, &context),
                kind => {
                    self.addon_host(kind, &context)?
                        .result(reference, context)
                        .await
                }
            }
        })
    }

    fn send<'a>(
        &'a self,
        reference: EvalHandleRef,
        message: String,
        context: EvalHandleCallContext,
    ) -> ExtensionFuture<'a, EvalHandleSnapshot> {
        Box::pin(async move {
            match reference.kind {
                EvalHandleKind::Agent => self.agent_send(reference, message, &context).await,
                kind => {
                    self.addon_host(kind, &context)?
                        .send(reference, message, context)
                        .await
                }
            }
        })
    }

    fn cancel<'a>(
        &'a self,
        reference: EvalHandleRef,
        context: EvalHandleCallContext,
    ) -> ExtensionFuture<'a, EvalHandleCancelReceipt> {
        Box::pin(async move {
            match reference.kind {
                EvalHandleKind::Agent => self.agent_cancel(reference, &context).await,
                kind => {
                    self.addon_host(kind, &context)?
                        .cancel(reference, context)
                        .await
                }
            }
        })
    }

    fn output<'a>(
        &'a self,
        reference: EvalHandleRef,
        request: EvalHandleOutputRequest,
        context: EvalHandleCallContext,
    ) -> ExtensionFuture<'a, EvalHandleOutputSnapshot> {
        Box::pin(async move {
            match reference.kind {
                EvalHandleKind::Agent => self.agent_output(reference, request, &context),
                kind => {
                    self.addon_host(kind, &context)?
                        .output(reference, request, context)
                        .await
                }
            }
        })
    }
}
