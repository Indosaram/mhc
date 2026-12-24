//! Workpool eval handles (`docs/cleanroom/specs/delegation-defaults.md` §2.4): a cell's
//! `handle(pool)` / `wait([pool])` reach a pool through `{kind: workpool, id: <pool_id>,
//! run_epoch: 0}`. The task extension's eval handle host forwards these refs here (the
//! [`WorkpoolAddon`](crate::WorkpoolAddon) claims the kind); updates follow the engine's events.
use crate::engine::{PoolEngine, aggregate_results};
use crate::model::{ItemStatus, PoolError, PoolRecord, PoolStatus, codes, validate_pool_id};
use maho_ext_api::{
    EvalHandleCallContext, EvalHandleCancelReceipt, EvalHandleHost, EvalHandleOutcome,
    EvalHandleOutputRequest, EvalHandleOutputSnapshot, EvalHandlePhase, EvalHandleRef,
    EvalHandleSnapshot, EvalHandleWatch, ExtensionFailure, ExtensionFuture,
};
use maho_task::eval_handles::{
    Revisions, codes as handle_codes, failure, rejected, slice_output, watch_changes,
};
use serde_json::Value;
use std::sync::Arc;

/// The workpool handle host of one engine (one task state directory).
pub struct PoolHandles {
    engine: PoolEngine,
    revisions: Arc<Revisions>,
}

/// Where a pool stands for a handle.
enum State {
    /// Still accepting pushes: `wait()` would never settle.
    Open,
    Settled(EvalHandlePhase, String),
}

impl PoolHandles {
    pub fn new(engine: PoolEngine) -> Self {
        Self {
            engine,
            revisions: Arc::default(),
        }
    }

    /// The pool of `reference` with its logged yields folded in, fenced for `owner`.
    fn record(
        engine: &PoolEngine,
        reference: &EvalHandleRef,
        owner: &str,
    ) -> Result<PoolRecord, ExtensionFailure> {
        if reference.run_epoch != 0 {
            return Err(failure(
                handle_codes::STALE,
                format!(
                    "workpool handle {} has run_epoch {}; pools use 0",
                    reference.id, reference.run_epoch
                ),
            ));
        }
        let lost = || failure(handle_codes::LOST, format!("no pool {}", reference.id));
        validate_pool_id(&reference.id).map_err(|_| lost())?;
        engine
            .inspect(owner, &reference.id)
            .map_err(|error: PoolError| match error.code {
                codes::POOL_NOT_FOUND => lost(),
                codes::SCOPE_DENIED => failure(
                    handle_codes::FORBIDDEN,
                    format!("workpool {} belongs to another session", reference.id),
                ),
                _ => ExtensionFailure::new(error.to_string()),
            })
    }

    fn state(record: &PoolRecord) -> State {
        let total = record.items.len();
        let done = record
            .items
            .iter()
            .filter(|item| item.status.is_terminal())
            .count();
        let status = format!("{} {done}/{total}", record.status.as_str());
        let phase = match record.status {
            PoolStatus::Open => return State::Open,
            PoolStatus::Cancelled => EvalHandlePhase::Cancelled,
            PoolStatus::Closing => {
                let produced = record.all_terminal()
                    && record
                        .aggregate
                        .as_ref()
                        .is_some_and(|aggregate| aggregate.generation == record.generation);
                if !produced {
                    EvalHandlePhase::Pending
                } else if record
                    .items
                    .iter()
                    .all(|item| item.status == ItemStatus::Completed)
                {
                    EvalHandlePhase::Succeeded
                } else {
                    EvalHandlePhase::Failed
                }
            }
        };
        State::Settled(phase, status)
    }

    fn open(reference: &EvalHandleRef) -> ExtensionFailure {
        failure(
            handle_codes::POOL_OPEN,
            format!(
                "workpool {} is still open; close it before waiting on it",
                reference.id
            ),
        )
    }

    fn snapshot(
        engine: &PoolEngine,
        revisions: &Revisions,
        reference: &EvalHandleRef,
        owner: &str,
    ) -> Result<EvalHandleSnapshot, ExtensionFailure> {
        let record = match Self::record(engine, reference, owner) {
            Ok(record) => record,
            Err(error) if error.code.as_deref() == Some(handle_codes::LOST) => {
                return Ok(revisions.snapshot(
                    reference,
                    EvalHandlePhase::Lost,
                    "missing".to_owned(),
                ));
            }
            Err(error) => return Err(error),
        };
        match Self::state(&record) {
            State::Open => Err(Self::open(reference)),
            State::Settled(phase, status) => Ok(revisions.snapshot(reference, phase, status)),
        }
    }

    fn watch_now(
        &self,
        references: &[EvalHandleRef],
        context: &EvalHandleCallContext,
    ) -> Result<EvalHandleWatch, ExtensionFailure> {
        let owner = context.owner_session_id.clone();
        let changes = self.engine.subscribe();
        let initial = references
            .iter()
            .map(|reference| Self::snapshot(&self.engine, &self.revisions, reference, &owner))
            .collect::<Result<Vec<_>, _>>()?;
        let engine = self.engine.clone();
        let revisions = Arc::clone(&self.revisions);
        Ok(watch_changes(
            references,
            initial,
            changes,
            move |reference| Self::snapshot(&engine, &revisions, reference, &owner).ok(),
            || {},
        ))
    }

    fn result_now(
        &self,
        reference: EvalHandleRef,
        context: &EvalHandleCallContext,
    ) -> Result<EvalHandleOutcome, ExtensionFailure> {
        let record = match Self::record(&self.engine, &reference, &context.owner_session_id) {
            Ok(record) => record,
            Err(error) if error.code.as_deref() == Some(handle_codes::LOST) => {
                let message = error.message;
                return Ok(rejected(reference, handle_codes::LOST, message, None));
            }
            Err(error) => return Err(error),
        };
        let aggregate = Value::Array(aggregate_results(&record));
        Ok(match Self::state(&record) {
            State::Open => return Err(Self::open(&reference)),
            State::Settled(EvalHandlePhase::Succeeded, _) => EvalHandleOutcome::Fulfilled {
                reference,
                value: aggregate,
            },
            State::Settled(EvalHandlePhase::Failed, _) => {
                let failed = record
                    .items
                    .iter()
                    .filter(|item| item.status != ItemStatus::Completed)
                    .count();
                let message = format!(
                    "{failed} of {} keys of workpool {} did not succeed",
                    record.items.len(),
                    record.pool_id
                );
                rejected(
                    reference,
                    handle_codes::WORKPOOL_FAILED,
                    message,
                    Some(aggregate),
                )
            }
            State::Settled(EvalHandlePhase::Cancelled, _) => {
                let message = format!("workpool {} was cancelled", record.pool_id);
                rejected(reference, handle_codes::CANCELLED, message, Some(aggregate))
            }
            State::Settled(_, status) => {
                return Err(ExtensionFailure::new(format!(
                    "workpool {} is still running ({status}); wait() for it before asking for its result",
                    record.pool_id
                )));
            }
        })
    }

    fn cancel_now(
        &self,
        reference: EvalHandleRef,
        context: &EvalHandleCallContext,
    ) -> Result<EvalHandleCancelReceipt, ExtensionFailure> {
        let owner = &context.owner_session_id;
        let record = Self::record(&self.engine, &reference, owner)?;
        let settled = match Self::state(&record) {
            State::Settled(phase, _) if phase != EvalHandlePhase::Pending => Some(phase),
            _ => None,
        };
        // A cancelled pool may have workers that refused: those are tried again.
        if let Some(phase) = settled
            && phase != EvalHandlePhase::Cancelled
        {
            return Ok(EvalHandleCancelReceipt {
                reference,
                cancelled: false,
                phase,
            });
        }
        let (_, refused) = self
            .engine
            .cancel(owner, &reference.id)
            .map_err(|error| ExtensionFailure::new(error.to_string()))?;
        if !refused.is_empty() {
            return Err(ExtensionFailure::new(format!(
                "The pool is cancelled, but: {}",
                refused.join("; ")
            )));
        }
        Ok(EvalHandleCancelReceipt {
            reference,
            cancelled: settled.is_none(),
            phase: EvalHandlePhase::Cancelled,
        })
    }

    fn output_now(
        &self,
        reference: EvalHandleRef,
        request: EvalHandleOutputRequest,
        context: &EvalHandleCallContext,
    ) -> Result<EvalHandleOutputSnapshot, ExtensionFailure> {
        let record = Self::record(&self.engine, &reference, &context.owner_session_id)?;
        let text = record.inspect_json().to_string();
        Ok(slice_output(reference, &text, request))
    }
}

impl EvalHandleHost for PoolHandles {
    fn watch<'a>(
        &'a self,
        references: Vec<EvalHandleRef>,
        context: EvalHandleCallContext,
    ) -> ExtensionFuture<'a, EvalHandleWatch> {
        Box::pin(async move { self.watch_now(&references, &context) })
    }

    fn result<'a>(
        &'a self,
        reference: EvalHandleRef,
        context: EvalHandleCallContext,
    ) -> ExtensionFuture<'a, EvalHandleOutcome> {
        Box::pin(async move { self.result_now(reference, &context) })
    }

    fn send<'a>(
        &'a self,
        reference: EvalHandleRef,
        _message: String,
        _context: EvalHandleCallContext,
    ) -> ExtensionFuture<'a, EvalHandleSnapshot> {
        Box::pin(async move {
            Err(failure(
                handle_codes::UNSUPPORTED,
                format!(
                    "workpool {} takes no messages; push items instead",
                    reference.id
                ),
            ))
        })
    }

    fn cancel<'a>(
        &'a self,
        reference: EvalHandleRef,
        context: EvalHandleCallContext,
    ) -> ExtensionFuture<'a, EvalHandleCancelReceipt> {
        Box::pin(async move { self.cancel_now(reference, &context) })
    }

    fn output<'a>(
        &'a self,
        reference: EvalHandleRef,
        request: EvalHandleOutputRequest,
        context: EvalHandleCallContext,
    ) -> ExtensionFuture<'a, EvalHandleOutputSnapshot> {
        Box::pin(async move { self.output_now(reference, request, &context) })
    }
}
