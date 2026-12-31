//! Port of senpi `packages/agent/src/execution/coordinator.ts`.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use maho_ai::types::BoxFuture;
use serde_json::json;

use crate::durable::store::{DurableStore, StoreValue, StoreWrite};
use crate::durable::store_admission::AdmissionLine;

use super::coordinator_codec::{
    BatchRecordCorruptError, decode_batch_decision, decode_batch_record, decode_call_outcome,
    decode_consent_record, decode_prepare_reply,
};
use super::coordinator_consent::{
    ConsentStep, RawConsentResult, gate_raw_call, resolve_frozen_consent,
};
use super::coordinator_plan::{abort_cause, build_batch_manifest, settled_outcome};
use super::coordinator_types::{
    BatchConsent, BatchDecision, BatchExecutorFactory, BatchPlan, BatchRecord, BatchResult,
    CallOutcome, ConsentRecord, ExecutionRef, ManifestCall, NotRunCause, PrepareCallPayload,
    PrepareReply, PrepareRequest, SettleReply,
};

const PREFIX: &str = "execution.batch:";

fn key_of(issuer: &str, batch_id: &str) -> String {
    format!(
        "{PREFIX}{}",
        serde_json::to_string(&[issuer, batch_id]).unwrap_or_default()
    )
}

fn subkey_prefix(base_key: &str) -> String {
    format!("{base_key}:")
}

fn decision_key(base_key: &str) -> String {
    format!("{base_key}:d")
}

fn prepare_key(base_key: &str, index: usize) -> String {
    format!("{base_key}:p:{index}")
}

fn consent_key(base_key: &str, index: usize) -> String {
    format!("{base_key}:c:{index}")
}

fn release_key(base_key: &str, index: usize) -> String {
    format!("{base_key}:r:{index}")
}

fn outcome_key(base_key: &str, index: usize) -> String {
    format!("{base_key}:o:{index}")
}

fn parse_subkey_index(raw: &str, size: usize) -> Result<usize, String> {
    let idx = raw
        .parse::<usize>()
        .map_err(|_| BatchRecordCorruptError.to_string())?;
    if idx >= size {
        return Err(BatchRecordCorruptError.to_string());
    }
    Ok(idx)
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("batch {0} already has a different durable manifest")]
pub struct BatchManifestConflictError(pub String);

pub struct BatchCoordinatorOptions {
    pub issuer: String,
    pub store: Arc<dyn DurableStore>,
    pub epoch: u64,
    pub admission: AdmissionLine,
    pub executor: BatchExecutorFactory,
    pub consent: Option<Arc<dyn BatchConsent>>,
}

pub trait BatchCoordinator: Send + Sync {
    fn run(&self, plan: BatchPlan) -> BoxFuture<'_, Result<BatchResult, String>>;
    fn read(&self, batch_id: &str) -> BoxFuture<'_, Result<Option<BatchRecord>, String>>;
}

struct StoreBatchCoordinator {
    issuer: String,
    store: Arc<dyn DurableStore>,
    epoch: u64,
    admission: AdmissionLine,
    executor: BatchExecutorFactory,
    consent: Option<Arc<dyn BatchConsent>>,
}

impl StoreBatchCoordinator {
    async fn read_inner(&self, batch_id: &str) -> Result<Option<BatchRecord>, String> {
        let base = key_of(&self.issuer, batch_id);
        let value = self
            .store
            .get_document(&base)
            .await
            .map_err(|e| e.to_string())?;
        let Some(v) = value else {
            return Ok(None);
        };
        let mut record = decode_batch_record(&v).map_err(|e| e.to_string())?;
        let size = record.manifest.calls.len();
        let prefix = subkey_prefix(&base);
        let subdocs = self
            .store
            .scan_documents(&prefix)
            .await
            .map_err(|e| e.to_string())?;
        for doc in subdocs {
            let suffix = doc
                .key
                .strip_prefix(&prefix)
                .ok_or_else(|| BatchRecordCorruptError.to_string())?;
            if suffix == "d" {
                record.decision =
                    Some(decode_batch_decision(&doc.data).map_err(|e| e.to_string())?);
            } else if let Some(idx_str) = suffix.strip_prefix("p:") {
                let idx = parse_subkey_index(idx_str, size)?;
                record.prepares[idx] =
                    Some(decode_prepare_reply(&doc.data).map_err(|e| e.to_string())?);
            } else if let Some(idx_str) = suffix.strip_prefix("c:") {
                let idx = parse_subkey_index(idx_str, size)?;
                let consent = decode_consent_record(&doc.data).map_err(|e| e.to_string())?;
                let consents = record.consents.get_or_insert_with(|| vec![None; size]);
                consents[idx] = Some(consent);
            } else if let Some(idx_str) = suffix.strip_prefix("r:") {
                let idx = parse_subkey_index(idx_str, size)?;
                let released = doc
                    .data
                    .as_bool()
                    .ok_or_else(|| BatchRecordCorruptError.to_string())?;
                record.released[idx] = released;
            } else if let Some(idx_str) = suffix.strip_prefix("o:") {
                let idx = parse_subkey_index(idx_str, size)?;
                record.outcomes[idx] =
                    Some(decode_call_outcome(&doc.data).map_err(|e| e.to_string())?);
            } else {
                return Err(BatchRecordCorruptError.to_string());
            }
        }
        Ok(Some(record))
    }

    async fn persist_step(
        &self,
        batch_id: &str,
        key: String,
        doc: StoreValue,
        step: &str,
        call: Option<&ManifestCall>,
    ) -> Result<(), String> {
        let data = json!({
            "batchId": batch_id,
            "step": step,
            "executionId": call.map(|c| c.execution_id.as_str()),
        });
        let store = Arc::clone(&self.store);
        let epoch = self.epoch;
        self.admission
            .admit(|| async move {
                store
                    .commit(
                        epoch,
                        vec![
                            StoreWrite::Append {
                                id: store.mint_id(),
                                kind: "execution.batch".to_owned(),
                                data,
                            },
                            StoreWrite::Put { key, data: doc },
                        ],
                        Box::new(|_| {}),
                    )
                    .await
                    .map_err(|e| e.to_string())
            })
            .await?;
        Ok(())
    }
}

impl BatchCoordinator for StoreBatchCoordinator {
    fn read(&self, batch_id: &str) -> BoxFuture<'_, Result<Option<BatchRecord>, String>> {
        let batch_id = batch_id.to_owned();
        Box::pin(async move { self.read_inner(&batch_id).await })
    }

    fn run(&self, plan: BatchPlan) -> BoxFuture<'_, Result<BatchResult, String>> {
        Box::pin(async move {
            let manifest = build_batch_manifest(&self.issuer, &plan);
            let base_key = key_of(&self.issuer, &plan.batch_id);
            let size = manifest.calls.len();
            let mut record = match self.read_inner(&plan.batch_id).await? {
                None => {
                    let initial = BatchRecord {
                        manifest: manifest.clone(),
                        prepares: vec![None; size],
                        decision: None,
                        released: vec![false; size],
                        outcomes: vec![None; size],
                        consents: None,
                    };
                    let doc = serde_json::to_value(&initial).map_err(|e| e.to_string())?;
                    self.persist_step(&plan.batch_id, base_key.clone(), doc, "manifest", None)
                        .await?;
                    initial
                }
                Some(existing) => {
                    if existing.manifest.manifest_digest != manifest.manifest_digest {
                        return Err(BatchManifestConflictError(plan.batch_id).to_string());
                    }
                    existing
                }
            };

            let make_ref = |call: &ManifestCall| ExecutionRef {
                issuer: self.issuer.clone(),
                execution_id: call.execution_id.clone(),
                generation: manifest.generation,
            };

            if record.decision.is_none() {
                for call in &manifest.calls {
                    let idx = call.source_index;
                    let existing_reply = record.prepares.get(idx).and_then(|r| r.clone());
                    let reply = match existing_reply {
                        Some(r) => r,
                        None => {
                            if let Some(gate) = &self.consent {
                                let recorded_consent = record
                                    .consents
                                    .as_ref()
                                    .and_then(|c| c.get(idx).cloned().flatten());
                                let batch_id = plan.batch_id.clone();
                                let c_key = consent_key(&base_key, idx);
                                let saved_consent: Arc<Mutex<Option<ConsentRecord>>> =
                                    Arc::new(Mutex::new(None));
                                let saved_consent_c = Arc::clone(&saved_consent);
                                let step_res = gate_raw_call(ConsentStep {
                                    consent: gate.as_ref(),
                                    executor: (self.executor)(&call.executor),
                                    exec_ref: make_ref(call),
                                    call,
                                    lease_until: manifest.lease_until,
                                    recorded: recorded_consent,
                                    record: Box::new(move |answered| {
                                        let c_key = c_key.clone();
                                        let batch_id = batch_id.clone();
                                        let saved_consent_c = Arc::clone(&saved_consent_c);
                                        Box::pin(async move {
                                            let doc = serde_json::to_value(&answered)
                                                .map_err(|e| e.to_string())?;
                                            self.persist_step(
                                                &batch_id,
                                                c_key,
                                                doc,
                                                "consent",
                                                Some(call),
                                            )
                                            .await?;
                                            *saved_consent_c
                                                .lock()
                                                .unwrap_or_else(|p| p.into_inner()) =
                                                Some(answered);
                                            Ok(())
                                        })
                                    }),
                                })
                                .await?;
                                if let Some(answered) = saved_consent
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner())
                                    .take()
                                {
                                    let consents =
                                        record.consents.get_or_insert_with(|| vec![None; size]);
                                    consents[idx] = Some(answered);
                                }
                                match step_res {
                                    RawConsentResult::Blocked(blocked_reply) => {
                                        let doc = serde_json::to_value(&blocked_reply)
                                            .map_err(|e| e.to_string())?;
                                        self.persist_step(
                                            &plan.batch_id,
                                            prepare_key(&base_key, idx),
                                            doc,
                                            "prepare",
                                            Some(call),
                                        )
                                        .await?;
                                        record.prepares[idx] = Some(blocked_reply.clone());
                                        blocked_reply
                                    }
                                    RawConsentResult::Allowed { authorized_digest } => {
                                        let r = (self.executor)(&call.executor)
                                            .prepare(PrepareRequest {
                                                issuer: self.issuer.clone(),
                                                execution_id: call.execution_id.clone(),
                                                generation: manifest.generation,
                                                batch_id: manifest.batch_id.clone(),
                                                manifest_digest: manifest.manifest_digest.clone(),
                                                scope: manifest.scope.clone(),
                                                workspace: manifest.workspace.clone(),
                                                admitted_at: manifest.admitted_at,
                                                lease_until: manifest.lease_until,
                                                request_digest: call.request_digest.clone(),
                                                call: PrepareCallPayload {
                                                    name: call.name.clone(),
                                                    args: call.args.clone(),
                                                },
                                                authorized_digest,
                                            })
                                            .await?;
                                        let doc =
                                            serde_json::to_value(&r).map_err(|e| e.to_string())?;
                                        self.persist_step(
                                            &plan.batch_id,
                                            prepare_key(&base_key, idx),
                                            doc,
                                            "prepare",
                                            Some(call),
                                        )
                                        .await?;
                                        record.prepares[idx] = Some(r.clone());
                                        r
                                    }
                                }
                            } else {
                                let r = (self.executor)(&call.executor)
                                    .prepare(PrepareRequest {
                                        issuer: self.issuer.clone(),
                                        execution_id: call.execution_id.clone(),
                                        generation: manifest.generation,
                                        batch_id: manifest.batch_id.clone(),
                                        manifest_digest: manifest.manifest_digest.clone(),
                                        scope: manifest.scope.clone(),
                                        workspace: manifest.workspace.clone(),
                                        admitted_at: manifest.admitted_at,
                                        lease_until: manifest.lease_until,
                                        request_digest: call.request_digest.clone(),
                                        call: PrepareCallPayload {
                                            name: call.name.clone(),
                                            args: call.args.clone(),
                                        },
                                        authorized_digest: None,
                                    })
                                    .await?;
                                let doc = serde_json::to_value(&r).map_err(|e| e.to_string())?;
                                self.persist_step(
                                    &plan.batch_id,
                                    prepare_key(&base_key, idx),
                                    doc,
                                    "prepare",
                                    Some(call),
                                )
                                .await?;
                                record.prepares[idx] = Some(r.clone());
                                r
                            }
                        }
                    };
                    if abort_cause(&reply).is_some() {
                        break;
                    }
                }

                let mut aborted = record
                    .prepares
                    .iter()
                    .any(|r| r.as_ref().is_some_and(|p| abort_cause(p).is_some()));

                if !aborted {
                    for call in &manifest.calls {
                        let idx = call.source_index;
                        let Some(PrepareReply::PreparedAwaitingConsent { frozen_digest }) =
                            record.prepares.get(idx).and_then(|r| r.as_ref()).cloned()
                        else {
                            continue;
                        };
                        let Some(gate) = &self.consent else {
                            return Err(format!(
                                "batch {}: a call awaits consent but none is configured",
                                plan.batch_id
                            ));
                        };
                        let recorded_consent = record
                            .consents
                            .as_ref()
                            .and_then(|c| c.get(idx).cloned().flatten());
                        let batch_id = plan.batch_id.clone();
                        let c_key = consent_key(&base_key, idx);
                        let saved_consent: Arc<Mutex<Option<ConsentRecord>>> =
                            Arc::new(Mutex::new(None));
                        let saved_consent_c = Arc::clone(&saved_consent);
                        let resolved = resolve_frozen_consent(
                            ConsentStep {
                                consent: gate.as_ref(),
                                executor: (self.executor)(&call.executor),
                                exec_ref: make_ref(call),
                                call,
                                lease_until: manifest.lease_until,
                                recorded: recorded_consent,
                                record: Box::new(move |answered| {
                                    let c_key = c_key.clone();
                                    let batch_id = batch_id.clone();
                                    let saved_consent_c = Arc::clone(&saved_consent_c);
                                    Box::pin(async move {
                                        let doc = serde_json::to_value(&answered)
                                            .map_err(|e| e.to_string())?;
                                        self.persist_step(
                                            &batch_id,
                                            c_key,
                                            doc,
                                            "consent",
                                            Some(call),
                                        )
                                        .await?;
                                        *saved_consent_c
                                            .lock()
                                            .unwrap_or_else(|p| p.into_inner()) = Some(answered);
                                        Ok(())
                                    })
                                }),
                            },
                            &frozen_digest,
                        )
                        .await?;
                        if let Some(answered) = saved_consent
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .take()
                        {
                            let consents = record.consents.get_or_insert_with(|| vec![None; size]);
                            consents[idx] = Some(answered);
                        }
                        let doc = serde_json::to_value(&resolved).map_err(|e| e.to_string())?;
                        self.persist_step(
                            &plan.batch_id,
                            prepare_key(&base_key, idx),
                            doc,
                            "prepare",
                            Some(call),
                        )
                        .await?;
                        if abort_cause(&resolved).is_some() {
                            aborted = true;
                        }
                        record.prepares[idx] = Some(resolved);
                        if aborted {
                            break;
                        }
                    }
                }

                let decision = if aborted {
                    BatchDecision::Abort
                } else {
                    BatchDecision::Release
                };
                let doc = serde_json::to_value(decision).map_err(|e| e.to_string())?;
                self.persist_step(
                    &plan.batch_id,
                    decision_key(&base_key),
                    doc,
                    "decision",
                    None,
                )
                .await?;
                record.decision = Some(decision);
            }

            let cause = record
                .prepares
                .iter()
                .filter_map(|r| r.as_ref().and_then(abort_cause))
                .next()
                .unwrap_or(NotRunCause::BatchAbort);

            for call in &manifest.calls {
                let idx = call.source_index;
                if record.outcomes[idx].is_some() {
                    continue;
                }
                let reply = record.prepares[idx].clone();
                let outcome = match reply {
                    Some(PrepareReply::Settled { outcome }) => {
                        Some(settled_outcome(SettleReply::Settled { outcome }))
                    }
                    Some(PrepareReply::Blocked { result }) => {
                        let _ = (self.executor)(&call.executor)
                            .abort(make_ref(call))
                            .await?;
                        Some(CallOutcome::Blocked { result })
                    }
                    other => {
                        if record.decision == Some(BatchDecision::Abort) {
                            if other.is_some() {
                                let _ = (self.executor)(&call.executor)
                                    .abort(make_ref(call))
                                    .await?;
                            }
                            Some(CallOutcome::NotRun { cause })
                        } else {
                            None
                        }
                    }
                };
                if let Some(outcome) = outcome {
                    let doc = serde_json::to_value(&outcome).map_err(|e| e.to_string())?;
                    self.persist_step(
                        &plan.batch_id,
                        outcome_key(&base_key, idx),
                        doc,
                        "outcome",
                        Some(call),
                    )
                    .await?;
                    record.outcomes[idx] = Some(outcome);
                }
            }

            // Build O(N + E) dependency tracker so releasing waves and handling completions is O(N).
            let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); size];
            let mut unmet_deps: Vec<usize> = vec![0; size];
            let mut is_finished: Vec<bool> = vec![false; size];
            for call in &manifest.calls {
                let idx = call.source_index;
                unmet_deps[idx] = call.depends_on.len();
                for &dep in &call.depends_on {
                    if let Some(list) = dependents.get_mut(dep) {
                        list.push(idx);
                    }
                }
            }
            let mark_finished = |start: usize,
                                 outcomes: &[Option<CallOutcome>],
                                 dependents: &[Vec<usize>],
                                 unmet_deps: &mut [usize],
                                 is_finished: &mut [bool]| {
                let mut stack = vec![start];
                while let Some(idx) = stack.pop() {
                    if is_finished[idx] || outcomes[idx].is_none() || unmet_deps[idx] != 0 {
                        continue;
                    }
                    is_finished[idx] = true;
                    for &child in &dependents[idx] {
                        unmet_deps[child] = unmet_deps[child].saturating_sub(1);
                        if unmet_deps[child] == 0 && outcomes[child].is_some() {
                            stack.push(child);
                        }
                    }
                }
            };
            for call in &manifest.calls {
                let idx = call.source_index;
                if record.outcomes[idx].is_some() && unmet_deps[idx] == 0 {
                    mark_finished(
                        idx,
                        &record.outcomes,
                        &dependents,
                        &mut unmet_deps,
                        &mut is_finished,
                    );
                }
            }

            let mut pending_indices: Vec<usize> = manifest
                .calls
                .iter()
                .map(|c| c.source_index)
                .filter(|&i| record.outcomes[i].is_none())
                .collect();
            let mut inflight_indices = HashSet::<usize>::new();
            let (tx, mut rx) =
                tokio::sync::mpsc::unbounded_channel::<(usize, Result<SettleReply, String>)>();
            loop {
                if !pending_indices.is_empty() {
                    let mut still_pending = Vec::new();
                    for index in pending_indices.drain(..) {
                        if record.outcomes[index].is_some() || inflight_indices.contains(&index) {
                            continue;
                        }
                        if !record.released[index] && unmet_deps[index] > 0 {
                            still_pending.push(index);
                            continue;
                        }
                        let call = &manifest.calls[index];
                        if !record.released[index] {
                            self.persist_step(
                                &plan.batch_id,
                                release_key(&base_key, index),
                                StoreValue::Bool(true),
                                "release",
                                Some(call),
                            )
                            .await?;
                            record.released[index] = true;
                        }
                        inflight_indices.insert(index);
                        let exec = (self.executor)(&call.executor);
                        let exec_ref = make_ref(call);
                        let tx_c = tx.clone();
                        maho_ai::wasm_rt::spawn(async move {
                            let res = exec.release(exec_ref).await;
                            let _ = tx_c.send((index, res));
                        });
                    }
                    pending_indices = still_pending;
                }
                if inflight_indices.is_empty() {
                    break;
                }
                let Some((index, res)) = rx.recv().await else {
                    break;
                };
                inflight_indices.remove(&index);
                let reply = res?;
                if let Some(call) = manifest.calls.get(index) {
                    let outcome = settled_outcome(reply);
                    let doc = serde_json::to_value(&outcome).map_err(|e| e.to_string())?;
                    self.persist_step(
                        &plan.batch_id,
                        outcome_key(&base_key, index),
                        doc,
                        "outcome",
                        Some(call),
                    )
                    .await?;
                    record.outcomes[index] = Some(outcome);
                    mark_finished(
                        index,
                        &record.outcomes,
                        &dependents,
                        &mut unmet_deps,
                        &mut is_finished,
                    );
                }
            }

            let decision = record.decision.ok_or_else(|| {
                format!("batch {} ended with an unsettled decision", plan.batch_id)
            })?;
            let mut final_outcomes = Vec::with_capacity(record.outcomes.len());
            for o in record.outcomes {
                match o {
                    Some(outcome) => final_outcomes.push(outcome),
                    None => {
                        return Err(format!(
                            "batch {} ended with an unsettled call",
                            plan.batch_id
                        ));
                    }
                }
            }
            Ok(BatchResult {
                decision,
                outcomes: final_outcomes,
            })
        })
    }
}

pub fn create_batch_coordinator(options: BatchCoordinatorOptions) -> Arc<dyn BatchCoordinator> {
    Arc::new(StoreBatchCoordinator {
        issuer: options.issuer,
        store: options.store,
        epoch: options.epoch,
        admission: options.admission,
        executor: options.executor,
        consent: options.consent,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use super::*;
    use crate::durable::store::{
        AdoptCallback, CommitResult, DurableStoreError, DurableStoreOptions, RecordScan,
        StoreDocument, StoreRecord, StoreSnapshot,
    };
    use crate::durable::store_admission::create_admission_line;
    use crate::durable::store_memory::{create_memory_store_medium, open_memory_store};
    use crate::execution::coordinator_plan::finished;
    use crate::execution::coordinator_types::{BatchCallPlan, BatchExecutor};
    use crate::execution::ledger_types::ExecutionOutcome;

    /// Legacy single-document O(N^2) coordinator kept callable for before/after benchmarking.
    struct LegacyStoreBatchCoordinator {
        issuer: String,
        store: Arc<dyn DurableStore>,
        epoch: u64,
        admission: AdmissionLine,
        executor: BatchExecutorFactory,
    }

    impl LegacyStoreBatchCoordinator {
        async fn read_inner(&self, batch_id: &str) -> Result<Option<BatchRecord>, String> {
            let value = self
                .store
                .get_document(&key_of(&self.issuer, batch_id))
                .await
                .map_err(|e| e.to_string())?;
            match value {
                None => Ok(None),
                Some(v) => decode_batch_record(&v).map(Some).map_err(|e| e.to_string()),
            }
        }

        async fn persist(
            &self,
            batch_id: &str,
            next: &BatchRecord,
            step: &str,
            call: Option<&ManifestCall>,
        ) -> Result<BatchRecord, String> {
            let key = key_of(&self.issuer, batch_id);
            let data = json!({
                "batchId": batch_id,
                "step": step,
                "executionId": call.map(|c| c.execution_id.as_str()),
            });
            let doc = serde_json::to_value(next).map_err(|e| e.to_string())?;
            let store = Arc::clone(&self.store);
            let epoch = self.epoch;
            self.admission
                .admit(|| async move {
                    store
                        .commit(
                            epoch,
                            vec![
                                StoreWrite::Append {
                                    id: store.mint_id(),
                                    kind: "execution.batch".to_owned(),
                                    data,
                                },
                                StoreWrite::Put { key, data: doc },
                            ],
                            Box::new(|_| {}),
                        )
                        .await
                        .map_err(|e| e.to_string())
                })
                .await?;
            Ok(next.clone())
        }

        async fn run(&self, plan: BatchPlan) -> Result<BatchResult, String> {
            let manifest = build_batch_manifest(&self.issuer, &plan);
            let mut record = match self.read_inner(&plan.batch_id).await? {
                None => {
                    let size = manifest.calls.len();
                    let initial = BatchRecord {
                        manifest: manifest.clone(),
                        prepares: vec![None; size],
                        decision: None,
                        released: vec![false; size],
                        outcomes: vec![None; size],
                        consents: None,
                    };
                    self.persist(&plan.batch_id, &initial, "manifest", None)
                        .await?
                }
                Some(existing) => existing,
            };
            let make_ref = |call: &ManifestCall| ExecutionRef {
                issuer: self.issuer.clone(),
                execution_id: call.execution_id.clone(),
                generation: manifest.generation,
            };
            if record.decision.is_none() {
                for call in &manifest.calls {
                    let r = (self.executor)(&call.executor)
                        .prepare(PrepareRequest {
                            issuer: self.issuer.clone(),
                            execution_id: call.execution_id.clone(),
                            generation: manifest.generation,
                            batch_id: manifest.batch_id.clone(),
                            manifest_digest: manifest.manifest_digest.clone(),
                            scope: manifest.scope.clone(),
                            workspace: manifest.workspace.clone(),
                            admitted_at: manifest.admitted_at,
                            lease_until: manifest.lease_until,
                            request_digest: call.request_digest.clone(),
                            call: PrepareCallPayload {
                                name: call.name.clone(),
                                args: call.args.clone(),
                            },
                            authorized_digest: None,
                        })
                        .await?;
                    let mut next = record.clone();
                    next.prepares[call.source_index] = Some(r.clone());
                    record = self
                        .persist(&plan.batch_id, &next, "prepare", Some(call))
                        .await?;
                    if abort_cause(&r).is_some() {
                        break;
                    }
                }
                let aborted = record
                    .prepares
                    .iter()
                    .any(|r| r.as_ref().is_some_and(|p| abort_cause(p).is_some()));
                let mut next = record.clone();
                next.decision = Some(if aborted {
                    BatchDecision::Abort
                } else {
                    BatchDecision::Release
                });
                record = self
                    .persist(&plan.batch_id, &next, "decision", None)
                    .await?;
            }
            let mut inflight_indices = HashSet::<usize>::new();
            let (tx, mut rx) =
                tokio::sync::mpsc::unbounded_channel::<(usize, Result<SettleReply, String>)>();
            loop {
                for call in &manifest.calls {
                    let index = call.source_index;
                    if record.outcomes[index].is_some() || inflight_indices.contains(&index) {
                        continue;
                    }
                    if !record.released[index] {
                        let ready = call
                            .depends_on
                            .iter()
                            .all(|&dep| finished(&manifest.calls, &record.outcomes, dep));
                        if !ready {
                            continue;
                        }
                        let mut next = record.clone();
                        next.released[index] = true;
                        record = self
                            .persist(&plan.batch_id, &next, "release", Some(call))
                            .await?;
                    }
                    inflight_indices.insert(index);
                    let exec = (self.executor)(&call.executor);
                    let exec_ref = make_ref(call);
                    let tx_c = tx.clone();
                    maho_ai::wasm_rt::spawn(async move {
                        let res = exec.release(exec_ref).await;
                        let _ = tx_c.send((index, res));
                    });
                }
                if inflight_indices.is_empty() {
                    break;
                }
                let Some((index, res)) = rx.recv().await else {
                    break;
                };
                inflight_indices.remove(&index);
                let reply = res?;
                if let Some(call) = manifest.calls.get(index) {
                    let mut next = record.clone();
                    next.outcomes[index] = Some(settled_outcome(reply));
                    record = self
                        .persist(&plan.batch_id, &next, "outcome", Some(call))
                        .await?;
                }
            }
            let decision = record.decision.expect("decision");
            let outcomes = record
                .outcomes
                .into_iter()
                .map(|o| o.expect("outcome"))
                .collect();
            Ok(BatchResult { decision, outcomes })
        }
    }

    struct CountingStore {
        inner: Arc<dyn DurableStore>,
        put_bytes: Arc<AtomicUsize>,
    }

    impl DurableStore for CountingStore {
        fn read_epoch(&self) -> BoxFuture<'_, Result<u64, DurableStoreError>> {
            self.inner.read_epoch()
        }
        fn read_head(&self) -> BoxFuture<'_, Result<u64, DurableStoreError>> {
            self.inner.read_head()
        }
        fn claim(&self, expected: u64, next: u64) -> BoxFuture<'_, Result<(), DurableStoreError>> {
            self.inner.claim(expected, next)
        }
        fn commit<'a>(
            &'a self,
            epoch: u64,
            writes: Vec<StoreWrite>,
            adopt: AdoptCallback<'a>,
        ) -> BoxFuture<'a, Result<CommitResult, DurableStoreError>> {
            let mut bytes = 0usize;
            for w in &writes {
                if let StoreWrite::Put { data, .. } = w {
                    bytes += serde_json::to_vec(data).map_or(0, |v| v.len());
                }
            }
            self.put_bytes.fetch_add(bytes, Ordering::Relaxed);
            self.inner.commit(epoch, writes, adopt)
        }
        fn mint_id(&self) -> String {
            self.inner.mint_id()
        }
        fn scan_records(
            &self,
            query: RecordScan,
        ) -> BoxFuture<'_, Result<Vec<StoreRecord>, DurableStoreError>> {
            self.inner.scan_records(query)
        }
        fn get_document(
            &self,
            key: &str,
        ) -> BoxFuture<'_, Result<Option<StoreValue>, DurableStoreError>> {
            self.inner.get_document(key)
        }
        fn scan_documents(
            &self,
            prefix: &str,
        ) -> BoxFuture<'_, Result<Vec<StoreDocument>, DurableStoreError>> {
            self.inner.scan_documents(prefix)
        }
        fn export_snapshot(&self) -> BoxFuture<'_, Result<StoreSnapshot, DurableStoreError>> {
            self.inner.export_snapshot()
        }
        fn import_snapshot(
            &self,
            epoch: u64,
            snapshot: StoreSnapshot,
        ) -> BoxFuture<'_, Result<(), DurableStoreError>> {
            self.inner.import_snapshot(epoch, snapshot)
        }
    }

    struct FastReadExecutor;

    impl BatchExecutor for FastReadExecutor {
        fn prepare(&self, req: PrepareRequest) -> BoxFuture<'_, Result<PrepareReply, String>> {
            Box::pin(async move {
                Ok(PrepareReply::Prepared {
                    frozen_digest: req.request_digest,
                })
            })
        }

        fn release(&self, exec_ref: ExecutionRef) -> BoxFuture<'_, Result<SettleReply, String>> {
            Box::pin(async move {
                Ok(SettleReply::Settled {
                    outcome: ExecutionOutcome::Result {
                        value: json!({ "content": format!("ok:{}", exec_ref.execution_id) }),
                        hooks_ran: true,
                        uncertain: false,
                    },
                })
            })
        }

        fn abort(&self, _exec_ref: ExecutionRef) -> BoxFuture<'_, Result<SettleReply, String>> {
            Box::pin(async move {
                Ok(SettleReply::Settled {
                    outcome: ExecutionOutcome::Cancelled {
                        hooks_ran: false,
                        uncertain: false,
                    },
                })
            })
        }
    }

    struct OutOfOrderExecutor {
        total: usize,
    }

    impl BatchExecutor for OutOfOrderExecutor {
        fn prepare(&self, req: PrepareRequest) -> BoxFuture<'_, Result<PrepareReply, String>> {
            Box::pin(async move {
                Ok(PrepareReply::Prepared {
                    frozen_digest: req.request_digest,
                })
            })
        }

        fn release(&self, exec_ref: ExecutionRef) -> BoxFuture<'_, Result<SettleReply, String>> {
            let total = self.total;
            Box::pin(async move {
                let idx: usize = exec_ref
                    .execution_id
                    .strip_prefix('c')
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                // Reverse delay so higher indices settle before lower indices.
                let delay_ms = ((total.saturating_sub(idx)) % 8) as u64;
                if delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
                Ok(SettleReply::Settled {
                    outcome: ExecutionOutcome::Result {
                        value: json!({ "index": idx }),
                        hooks_ran: true,
                        uncertain: false,
                    },
                })
            })
        }

        fn abort(&self, _exec_ref: ExecutionRef) -> BoxFuture<'_, Result<SettleReply, String>> {
            Box::pin(async move {
                Ok(SettleReply::Settled {
                    outcome: ExecutionOutcome::Cancelled {
                        hooks_ran: false,
                        uncertain: false,
                    },
                })
            })
        }
    }

    struct AbortAtExecutor {
        abort_id: String,
        aborted: Arc<Mutex<Vec<String>>>,
    }

    impl BatchExecutor for AbortAtExecutor {
        fn prepare(&self, req: PrepareRequest) -> BoxFuture<'_, Result<PrepareReply, String>> {
            let abort_id = self.abort_id.clone();
            Box::pin(async move {
                if req.execution_id == abort_id {
                    Ok(PrepareReply::BatchAbort)
                } else {
                    Ok(PrepareReply::Prepared {
                        frozen_digest: req.request_digest,
                    })
                }
            })
        }

        fn release(&self, _exec_ref: ExecutionRef) -> BoxFuture<'_, Result<SettleReply, String>> {
            Box::pin(async move { Err("release must not run on aborted batch".to_owned()) })
        }

        fn abort(&self, exec_ref: ExecutionRef) -> BoxFuture<'_, Result<SettleReply, String>> {
            let aborted = Arc::clone(&self.aborted);
            Box::pin(async move {
                aborted
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(exec_ref.execution_id);
                Ok(SettleReply::Settled {
                    outcome: ExecutionOutcome::Cancelled {
                        hooks_ran: false,
                        uncertain: false,
                    },
                })
            })
        }
    }

    struct FailingOnceExecutor {
        fail_id: String,
        failed_once: Arc<AtomicBool>,
    }

    impl BatchExecutor for FailingOnceExecutor {
        fn prepare(&self, req: PrepareRequest) -> BoxFuture<'_, Result<PrepareReply, String>> {
            Box::pin(async move {
                Ok(PrepareReply::Prepared {
                    frozen_digest: req.request_digest,
                })
            })
        }

        fn release(&self, exec_ref: ExecutionRef) -> BoxFuture<'_, Result<SettleReply, String>> {
            let fail_id = self.fail_id.clone();
            let failed_once = Arc::clone(&self.failed_once);
            Box::pin(async move {
                if exec_ref.execution_id == fail_id && !failed_once.swap(true, Ordering::SeqCst) {
                    return Err("simulated tool transport failure".to_owned());
                }
                Ok(SettleReply::Settled {
                    outcome: ExecutionOutcome::Result {
                        value: json!({ "ok": exec_ref.execution_id }),
                        hooks_ran: true,
                        uncertain: false,
                    },
                })
            })
        }

        fn abort(&self, _exec_ref: ExecutionRef) -> BoxFuture<'_, Result<SettleReply, String>> {
            Box::pin(async move {
                Ok(SettleReply::Settled {
                    outcome: ExecutionOutcome::Cancelled {
                        hooks_ran: false,
                        uncertain: false,
                    },
                })
            })
        }
    }

    fn make_parallel_plan(batch_id: &str, n: usize) -> BatchPlan {
        BatchPlan {
            batch_id: batch_id.to_owned(),
            scope: "scope".to_owned(),
            workspace: "workspace".to_owned(),
            generation: 1,
            admitted_at: 100,
            lease_until: 60_100,
            calls: (0..n)
                .map(|i| BatchCallPlan {
                    execution_id: format!("c{i}"),
                    executor: "local".to_owned(),
                    name: "read".to_owned(),
                    args: json!({ "path": format!("mod_{i:04}.rs") }),
                    sequential: false,
                })
                .collect(),
        }
    }

    async fn run_and_measure_put_bytes(n: usize) -> usize {
        let medium = create_memory_store_medium();
        let mem: Arc<dyn DurableStore> =
            Arc::new(open_memory_store(medium, DurableStoreOptions::default()));
        mem.claim(0, 1).await.expect("claim");
        let put_bytes = Arc::new(AtomicUsize::new(0));
        let store: Arc<dyn DurableStore> = Arc::new(CountingStore {
            inner: mem,
            put_bytes: Arc::clone(&put_bytes),
        });
        let exec: Arc<dyn BatchExecutor> = Arc::new(FastReadExecutor);
        let coordinator = create_batch_coordinator(BatchCoordinatorOptions {
            issuer: "issuer".to_owned(),
            store,
            epoch: 1,
            admission: create_admission_line(),
            executor: Arc::new(move |_| Arc::clone(&exec)),
            consent: None,
        });
        let res = coordinator
            .run(make_parallel_plan("scale-batch", n))
            .await
            .expect("batch run");
        assert_eq!(res.decision, BatchDecision::Release);
        assert_eq!(res.outcomes.len(), n);
        put_bytes.load(Ordering::Relaxed)
    }

    #[tokio::test]
    async fn coordinator_serialized_put_bytes_scale_linearly() {
        let bytes_5 = run_and_measure_put_bytes(5).await;
        let bytes_100 = run_and_measure_put_bytes(100).await;
        // 20x more calls must scale linearly (< 30x serialized Put bytes), not quadratically (~350x).
        assert!(
            bytes_100 < bytes_5 * 30,
            "quadratic Put serialization detected: n=5 wrote {bytes_5} bytes, n=100 wrote {bytes_100} bytes (ratio {:.1}x)",
            bytes_100 as f64 / bytes_5 as f64
        );
    }

    #[tokio::test]
    async fn coordinator_out_of_order_completion_preserves_order_and_read_record() {
        let n = 50usize;
        let store: Arc<dyn DurableStore> = Arc::new(open_memory_store(
            create_memory_store_medium(),
            DurableStoreOptions::default(),
        ));
        store.claim(0, 1).await.expect("claim");
        let exec: Arc<dyn BatchExecutor> = Arc::new(OutOfOrderExecutor { total: n });
        let coordinator = create_batch_coordinator(BatchCoordinatorOptions {
            issuer: "issuer".to_owned(),
            store,
            epoch: 1,
            admission: create_admission_line(),
            executor: Arc::new(move |_| Arc::clone(&exec)),
            consent: None,
        });
        let res = coordinator
            .run(make_parallel_plan("ooo-batch", n))
            .await
            .expect("ooo run");
        assert_eq!(res.decision, BatchDecision::Release);
        assert_eq!(res.outcomes.len(), n);
        for (i, outcome) in res.outcomes.iter().enumerate() {
            assert_eq!(
                outcome,
                &CallOutcome::Result {
                    value: json!({ "index": i })
                }
            );
        }
        let read_back = coordinator
            .read("ooo-batch")
            .await
            .expect("read")
            .expect("present");
        assert_eq!(read_back.decision, Some(BatchDecision::Release));
        assert!(read_back.released.iter().all(|&r| r));
        assert_eq!(read_back.outcomes.len(), n);
        for (i, outcome) in read_back.outcomes.iter().enumerate() {
            assert_eq!(
                outcome,
                &Some(CallOutcome::Result {
                    value: json!({ "index": i })
                })
            );
        }
    }

    #[tokio::test]
    async fn coordinator_abort_in_middle_persists_not_run_and_recovers() {
        let n = 50usize;
        let store: Arc<dyn DurableStore> = Arc::new(open_memory_store(
            create_memory_store_medium(),
            DurableStoreOptions::default(),
        ));
        store.claim(0, 1).await.expect("claim");
        let aborted = Arc::new(Mutex::new(Vec::new()));
        let exec: Arc<dyn BatchExecutor> = Arc::new(AbortAtExecutor {
            abort_id: "c25".to_owned(),
            aborted: Arc::clone(&aborted),
        });
        let coordinator = create_batch_coordinator(BatchCoordinatorOptions {
            issuer: "issuer".to_owned(),
            store: Arc::clone(&store),
            epoch: 1,
            admission: create_admission_line(),
            executor: Arc::new(move |_| Arc::clone(&exec)),
            consent: None,
        });
        let plan = make_parallel_plan("abort-mid", n);
        let res = coordinator.run(plan.clone()).await.expect("abort run");
        assert_eq!(res.decision, BatchDecision::Abort);
        assert_eq!(res.outcomes.len(), n);
        assert!(res.outcomes.iter().all(|o| {
            matches!(
                o,
                CallOutcome::NotRun {
                    cause: NotRunCause::BatchAbort
                }
            )
        }));
        let aborted_ids = aborted.lock().unwrap_or_else(|p| p.into_inner()).clone();
        assert_eq!(aborted_ids.len(), 26); // c0..=c25 were prepared and aborted

        // Recovery replay on the same store returns the exact same aborted result without re-running.
        let exec2: Arc<dyn BatchExecutor> = Arc::new(AbortAtExecutor {
            abort_id: "c25".to_owned(),
            aborted: Arc::new(Mutex::new(Vec::new())),
        });
        let recovered = create_batch_coordinator(BatchCoordinatorOptions {
            issuer: "issuer".to_owned(),
            store,
            epoch: 1,
            admission: create_admission_line(),
            executor: Arc::new(move |_| Arc::clone(&exec2)),
            consent: None,
        });
        let res2 = recovered.run(plan).await.expect("recovered run");
        assert_eq!(res2, res);
    }

    #[tokio::test]
    async fn coordinator_failing_tool_recovers_remaining_calls() {
        let n = 20usize;
        let store: Arc<dyn DurableStore> = Arc::new(open_memory_store(
            create_memory_store_medium(),
            DurableStoreOptions::default(),
        ));
        store.claim(0, 1).await.expect("claim");
        let failed_once = Arc::new(AtomicBool::new(false));
        let exec: Arc<dyn BatchExecutor> = Arc::new(FailingOnceExecutor {
            fail_id: "c7".to_owned(),
            failed_once: Arc::clone(&failed_once),
        });
        let plan = make_parallel_plan("fail-recover", n);
        let coordinator = create_batch_coordinator(BatchCoordinatorOptions {
            issuer: "issuer".to_owned(),
            store: Arc::clone(&store),
            epoch: 1,
            admission: create_admission_line(),
            executor: Arc::new({
                let exec = Arc::clone(&exec);
                move |_| Arc::clone(&exec)
            }),
            consent: None,
        });
        let err = coordinator
            .run(plan.clone())
            .await
            .expect_err("first run must fail on c7");
        assert!(err.contains("simulated tool transport failure"), "{err}");

        // Second run recovers from durable subdocuments and settles all remaining calls.
        let recovered = create_batch_coordinator(BatchCoordinatorOptions {
            issuer: "issuer".to_owned(),
            store,
            epoch: 1,
            admission: create_admission_line(),
            executor: Arc::new(move |_| Arc::clone(&exec)),
            consent: None,
        });
        let res = recovered.run(plan).await.expect("recovery succeeds");
        assert_eq!(res.decision, BatchDecision::Release);
        assert_eq!(res.outcomes.len(), n);
        for (i, outcome) in res.outcomes.iter().enumerate() {
            assert_eq!(
                outcome,
                &CallOutcome::Result {
                    value: json!({ "ok": format!("c{i}") })
                }
            );
        }
    }

    #[tokio::test]
    async fn coordinator_corrupt_subdocument_rejected() {
        let store: Arc<dyn DurableStore> = Arc::new(open_memory_store(
            create_memory_store_medium(),
            DurableStoreOptions::default(),
        ));
        store.claim(0, 1).await.expect("claim");
        let exec: Arc<dyn BatchExecutor> = Arc::new(FastReadExecutor);
        let coordinator = create_batch_coordinator(BatchCoordinatorOptions {
            issuer: "issuer".to_owned(),
            store: Arc::clone(&store),
            epoch: 1,
            admission: create_admission_line(),
            executor: Arc::new(move |_| Arc::clone(&exec)),
            consent: None,
        });
        coordinator
            .run(make_parallel_plan("corrupt-batch", 2))
            .await
            .expect("run");
        let bad_key = decision_key(&key_of("issuer", "corrupt-batch"));
        store
            .commit(
                1,
                vec![StoreWrite::Put {
                    key: bad_key,
                    data: json!("BOGUS"),
                }],
                Box::new(|_| {}),
            )
            .await
            .expect("inject corrupt decision");
        let err = coordinator
            .read("corrupt-batch")
            .await
            .expect_err("corrupt subdocument must be rejected");
        assert!(err.contains("invalid durable batch record"), "{err}");
    }

    #[tokio::test]
    async fn coordinator_batch_benchmark_before_and_after() {
        for n in [1usize, 5, 50, 100] {
            let plan = make_parallel_plan(&format!("bench-{n}"), n);
            let exec: Arc<dyn BatchExecutor> = Arc::new(FastReadExecutor);

            let legacy_store: Arc<dyn DurableStore> = Arc::new(open_memory_store(
                create_memory_store_medium(),
                DurableStoreOptions::default(),
            ));
            legacy_store.claim(0, 1).await.expect("claim legacy");
            let legacy = LegacyStoreBatchCoordinator {
                issuer: "issuer".to_owned(),
                store: Arc::clone(&legacy_store),
                epoch: 1,
                admission: create_admission_line(),
                executor: Arc::new({
                    let exec = Arc::clone(&exec);
                    move |_| Arc::clone(&exec)
                }),
            };
            let t0 = Instant::now();
            let legacy_res = legacy.run(plan.clone()).await.expect("legacy run");
            let legacy_us = t0.elapsed().as_micros();

            let new_store: Arc<dyn DurableStore> = Arc::new(open_memory_store(
                create_memory_store_medium(),
                DurableStoreOptions::default(),
            ));
            new_store.claim(0, 1).await.expect("claim new");
            let new_coord = create_batch_coordinator(BatchCoordinatorOptions {
                issuer: "issuer".to_owned(),
                store: Arc::clone(&new_store),
                epoch: 1,
                admission: create_admission_line(),
                executor: Arc::new(move |_| Arc::clone(&exec)),
                consent: None,
            });
            let t1 = Instant::now();
            let new_res = new_coord.run(plan).await.expect("new run");
            let new_us = t1.elapsed().as_micros();

            assert_eq!(legacy_res, new_res, "result mismatch for n={n}");
            assert_eq!(
                legacy
                    .read_inner(&format!("bench-{n}"))
                    .await
                    .expect("read legacy"),
                new_coord
                    .read(&format!("bench-{n}"))
                    .await
                    .expect("read new"),
                "BatchRecord mismatch for n={n}"
            );
            eprintln!("BENCH coordinator n={n:3} legacy={legacy_us}us new={new_us}us");
        }
    }
}
