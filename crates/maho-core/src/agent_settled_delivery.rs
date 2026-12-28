//! Port of senpi packages/coding-agent/src/core/agent-settled-delivery.ts.

use std::sync::{Arc, Mutex};

use tokio::sync::oneshot;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeferredTurnDisposition {
    Started,
    Delegated,
    FinishedWithoutStart,
}

/// A deferred turn that resolves once its disposition is known. Resolving twice is a no-op, so a
/// cancelled claim keeps its first disposition.
#[derive(Debug)]
pub struct DeferredTurnClaim {
    resolve: Arc<Mutex<Option<oneshot::Sender<DeferredTurnDisposition>>>>,
    receiver: Arc<tokio::sync::Mutex<Option<oneshot::Receiver<DeferredTurnDisposition>>>>,
}

impl DeferredTurnClaim {
    pub fn new() -> Self {
        let (sender, receiver) = oneshot::channel();
        Self {
            resolve: Arc::new(Mutex::new(Some(sender))),
            receiver: Arc::new(tokio::sync::Mutex::new(Some(receiver))),
        }
    }

    pub fn resolve(&self, disposition: DeferredTurnDisposition) {
        if let Some(sender) = self
            .resolve
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = sender.send(disposition);
        }
    }

    /// Awaits the disposition; returns None when the sender was dropped without resolving.
    pub async fn disposition(&self) -> Option<DeferredTurnDisposition> {
        let receiver = self.receiver.lock().await.take();
        match receiver {
            Some(receiver) => receiver.await.ok(),
            None => None,
        }
    }
}

impl Default for DeferredTurnClaim {
    fn default() -> Self {
        Self::new()
    }
}

pub type DeferredAgentSettledAction = Box<dyn FnOnce() + Send>;

#[derive(Default)]
pub struct DeferredAgentSettledBatch {
    pub actions: Vec<DeferredAgentSettledAction>,
    pub turn_claims: Vec<Arc<DeferredTurnClaim>>,
    /// Actions of another generation that never run. Dropping one settles its message, which takes other session
    /// locks: drop them only after releasing the delivery's own lock.
    pub cancelled: Vec<DeferredAgentSettledAction>,
}

/// Collects actions deferred until the agent settles for one abort generation; a generation
/// mismatch at finish drops the batch instead of running it.
#[derive(Default)]
pub struct AgentSettledDelivery {
    generation: Option<u64>,
    actions: Vec<DeferredAgentSettledAction>,
    turn_claims: Vec<Arc<DeferredTurnClaim>>,
}

impl AgentSettledDelivery {
    pub fn new() -> Self {
        Self::default()
    }

    /// True while `agent_settled` handlers run: a turn they trigger is deferred until the window closes.
    pub fn active(&self) -> bool {
        self.generation.is_some()
    }

    /// Opens a window; returns the actions of a window still open, see `cancel`.
    #[must_use]
    pub fn begin(&mut self, user_abort_generation: u64) -> Vec<DeferredAgentSettledAction> {
        let cancelled = self.cancel();
        self.generation = Some(user_abort_generation);
        cancelled
    }

    pub fn defer(&mut self, action: DeferredAgentSettledAction) -> bool {
        if self.generation.is_none() {
            return false;
        }
        self.actions.push(action);
        true
    }

    pub fn defer_trigger_turn(
        &mut self,
        action: impl FnOnce(Arc<DeferredTurnClaim>) + Send + 'static,
    ) -> bool {
        if self.generation.is_none() {
            return false;
        }
        let claim = Arc::new(DeferredTurnClaim::new());
        self.turn_claims.push(Arc::clone(&claim));
        self.actions.push(Box::new(move || action(claim)));
        true
    }

    pub fn finish(&mut self, user_abort_generation: u64) -> DeferredAgentSettledBatch {
        if self.generation != Some(user_abort_generation) {
            return DeferredAgentSettledBatch {
                cancelled: self.cancel(),
                ..Default::default()
            };
        }
        self.generation = None;
        DeferredAgentSettledBatch {
            actions: std::mem::take(&mut self.actions),
            turn_claims: std::mem::take(&mut self.turn_claims),
            cancelled: Vec::new(),
        }
    }

    /// Closes the window and returns its unrun actions, to be dropped after this delivery's lock is released.
    #[must_use]
    pub fn cancel(&mut self) -> Vec<DeferredAgentSettledAction> {
        for claim in std::mem::take(&mut self.turn_claims) {
            claim.resolve(DeferredTurnDisposition::FinishedWithoutStart);
        }
        self.generation = None;
        std::mem::take(&mut self.actions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn active_is_true_only_while_a_generation_is_open() {
        let mut delivery = AgentSettledDelivery::new();
        assert!(!delivery.active());
        drop(delivery.begin(1));
        assert!(delivery.active());
        delivery.finish(1);
        assert!(!delivery.active());
    }

    #[test]
    fn deferring_before_begin_is_refused() {
        let mut delivery = AgentSettledDelivery::new();
        assert!(!delivery.defer(Box::new(|| {})));
    }

    #[test]
    fn a_matching_generation_returns_the_batch() {
        let mut delivery = AgentSettledDelivery::new();
        let ran = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&ran);
        drop(delivery.begin(1));
        assert!(delivery.defer(Box::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        })));
        let mut batch = delivery.finish(1);
        assert_eq!(batch.actions.len(), 1);
        for action in batch.actions.drain(..) {
            action();
        }
        assert_eq!(ran.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_generation_mismatch_drops_the_batch() {
        let mut delivery = AgentSettledDelivery::new();
        drop(delivery.begin(1));
        delivery.defer(Box::new(|| {}));
        let batch = delivery.finish(2);
        assert!(batch.actions.is_empty());
        assert!(batch.turn_claims.is_empty());
    }

    #[tokio::test]
    async fn cancelling_resolves_pending_turn_claims() {
        let mut delivery = AgentSettledDelivery::new();
        drop(delivery.begin(1));
        let ran = Arc::new(AtomicUsize::new(0));
        let counter = ran.clone();
        assert!(delivery.defer_trigger_turn(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
        }));
        let claim = delivery.turn_claims[0].clone();
        drop(delivery.cancel());
        claim.resolve(DeferredTurnDisposition::Started);
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(1), claim.disposition())
                .await
                .expect("bounded cancellation disposition"),
            Some(DeferredTurnDisposition::FinishedWithoutStart)
        );
        assert!(delivery.generation.is_none());
        let batch = delivery.finish(1);
        assert!(batch.actions.is_empty());
        assert!(batch.turn_claims.is_empty());
        assert_eq!(ran.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn replacement_and_mismatched_finish_settle_claims_without_late_start() {
        for replacement in [false, true] {
            let mut delivery = AgentSettledDelivery::new();
            drop(delivery.begin(1));
            let ran = Arc::new(AtomicUsize::new(0));
            let counter = ran.clone();
            assert!(delivery.defer_trigger_turn(move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
            }));
            let claim = delivery.turn_claims[0].clone();
            if replacement {
                drop(delivery.begin(2));
            }
            let batch = delivery.finish(2);
            assert!(batch.actions.is_empty());
            drop(delivery.cancel());
            drop(delivery.cancel());
            claim.resolve(DeferredTurnDisposition::Started);
            assert_eq!(
                tokio::time::timeout(std::time::Duration::from_secs(1), claim.disposition())
                    .await
                    .expect("bounded retirement"),
                Some(DeferredTurnDisposition::FinishedWithoutStart)
            );
            assert_eq!(ran.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn a_turn_claim_resolves_once() {
        let claim = DeferredTurnClaim::new();
        claim.resolve(DeferredTurnDisposition::Started);
        claim.resolve(DeferredTurnDisposition::Delegated);
        assert_eq!(
            claim.disposition().await,
            Some(DeferredTurnDisposition::Started)
        );
    }
}
