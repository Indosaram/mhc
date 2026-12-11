//! Concurrency bounds shared by every task manager of the process (task-integration.md §16):
//! `task.global_concurrency` across all managers, and `task.provider_concurrency` /
//! `task.model_concurrency` per provider and per `provider/model` of the chosen model. They apply
//! on top of each manager's own `task.default_concurrency`.
use crate::credentials::split_model;
use crate::settings::TaskSettings;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// One bound of the process: its semaphore, the size it was last configured with, and the
/// permits still to be taken out of circulation after the size was lowered while they were held.
struct Bound {
    semaphore: Arc<Semaphore>,
    limit: usize,
    debt: Arc<AtomicUsize>,
}

/// One semaphore per bound, for the life of the process. A bound keeps its semaphore when its size
/// changes, so runs started before and after a settings change share one bound.
static POOLS: Mutex<Option<HashMap<String, Bound>>> = Mutex::new(None);

/// A process-wide pool a run must hold a permit of.
#[derive(Clone)]
pub(crate) struct Pool {
    semaphore: Arc<Semaphore>,
    debt: Arc<AtomicUsize>,
}

/// A held permit of a [`Pool`]. Dropping it returns the permit, unless the pool was made smaller
/// while it was held: then the permit is retired instead.
pub(crate) struct PoolPermit {
    permit: Option<OwnedSemaphorePermit>,
    debt: Arc<AtomicUsize>,
}

impl Drop for PoolPermit {
    fn drop(&mut self) {
        if let Some(permit) = self.permit.take()
            && self
                .debt
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |debt| {
                    debt.checked_sub(1)
                })
                .is_ok()
        {
            permit.forget();
        }
    }
}

impl Pool {
    /// Waits for a permit; `None` when the pool was closed.
    pub(crate) async fn acquire(&self) -> Option<PoolPermit> {
        let permit = Arc::clone(&self.semaphore).acquire_owned().await.ok()?;
        Some(PoolPermit {
            permit: Some(permit),
            debt: Arc::clone(&self.debt),
        })
    }

    #[cfg(test)]
    pub(crate) fn same_as(&self, other: &Pool) -> bool {
        Arc::ptr_eq(&self.semaphore, &other.semaphore)
    }

    #[cfg(test)]
    pub(crate) fn available_permits(&self) -> usize {
        self.semaphore.available_permits()
    }
}

/// Moves `bound` to `limit` permits in total, counting the ones held right now.
fn resize(bound: &mut Bound, limit: usize) {
    if limit > bound.limit {
        let grow = limit - bound.limit;
        // Permits not yet retired from the last shrink are simply kept instead of added.
        let owed = bound
            .debt
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |debt| {
                Some(debt - debt.min(grow))
            })
            .unwrap_or_default();
        bound.semaphore.add_permits(grow - owed.min(grow));
    } else if limit < bound.limit {
        let shrink = bound.limit - limit;
        let retired = bound.semaphore.forget_permits(shrink);
        bound.debt.fetch_add(shrink - retired, Ordering::SeqCst);
    }
    bound.limit = limit;
}

fn pool(key: String, limit: usize) -> Pool {
    let mut pools = POOLS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let bound = pools
        .get_or_insert_with(HashMap::new)
        .entry(key)
        .or_insert_with(|| Bound {
            semaphore: Arc::new(Semaphore::new(limit)),
            limit,
            debt: Arc::default(),
        });
    if bound.limit != limit {
        resize(bound, limit);
    }
    Pool {
        semaphore: Arc::clone(&bound.semaphore),
        debt: Arc::clone(&bound.debt),
    }
}

/// The process-wide bound over every run, when `task.global_concurrency` sets one.
pub(crate) fn global_pool(settings: &TaskSettings) -> Option<Pool> {
    (settings.global_concurrency > 0)
        .then(|| pool("global".to_owned(), settings.global_concurrency))
}

/// The provider and model pools a run of `model` must hold a permit of, in acquisition order
/// (provider, model). A bound of 0 or a missing entry is unlimited and yields no pool.
///
/// A run takes these before its manager slot and the global permit, so a run waiting on a busy
/// provider never holds a slot another provider's run could use.
pub(crate) fn pools_for(settings: &TaskSettings, model: Option<&str>) -> Vec<Pool> {
    let mut pools = Vec::new();
    let Some(model) = model.map(str::trim).filter(|model| !model.is_empty()) else {
        return pools;
    };
    if let Some((provider, _)) = split_model(model)
        && let Some(limit) = settings
            .provider_concurrency
            .get(provider)
            .copied()
            .filter(|limit| *limit > 0)
    {
        pools.push(pool(format!("provider:{provider}"), limit));
    }
    if let Some(limit) = settings
        .model_concurrency
        .get(model)
        .copied()
        .filter(|limit| *limit > 0)
    {
        pools.push(pool(format!("model:{model}"), limit));
    }
    pools
}

#[cfg(test)]
mod tests {
    use super::*;

    /// task-integration.md §16 test 2 (pool selection): `x/*` runs share the provider pool, a `y`
    /// run takes none.
    #[test]
    fn provider_and_model_pools() {
        let settings = TaskSettings {
            global_concurrency: 3,
            provider_concurrency: [("limits-x".to_owned(), 1)].into(),
            model_concurrency: [("limits-x/b".to_owned(), 2), ("z/c".to_owned(), 0)].into(),
            ..TaskSettings::default()
        };
        let first = pools_for(&settings, Some("limits-x/a"));
        let second = pools_for(&settings, Some("limits-x/b"));
        let other = pools_for(&settings, Some("y/c"));
        assert_eq!(first.len(), 1);
        assert_eq!(second.len(), 2);
        assert!(other.is_empty());
        assert!(first[0].same_as(&second[0]));
        assert_eq!(first[0].available_permits(), 1);
        assert!(pools_for(&settings, Some("z/c")).is_empty());
        let unlimited = TaskSettings {
            global_concurrency: 0,
            ..TaskSettings::default()
        };
        assert!(global_pool(&unlimited).is_none());
    }

    /// RevTask #3: a bound whose size changes keeps one semaphore, so runs under the old and the
    /// new size share it; a shrink below the held permits retires them as they come back.
    #[tokio::test]
    async fn resized_bound_keeps_one_semaphore() {
        // Given a provider bound of 2 with both permits held.
        let two = TaskSettings {
            provider_concurrency: [("limits-resize".to_owned(), 2)].into(),
            ..TaskSettings::default()
        };
        let before = pools_for(&two, Some("limits-resize/a"));
        let first = before[0].acquire().await.expect("permit");
        let second = before[0].acquire().await.expect("permit");
        // When the bound is lowered to 1.
        let one = TaskSettings {
            provider_concurrency: [("limits-resize".to_owned(), 1)].into(),
            ..TaskSettings::default()
        };
        let after = pools_for(&one, Some("limits-resize/a"));
        // Then both sizes use one semaphore, and only one permit is left once both return.
        assert!(before[0].same_as(&after[0]));
        drop(first);
        assert_eq!(after[0].available_permits(), 0);
        drop(second);
        assert_eq!(after[0].available_permits(), 1);
        // And raising it again adds the permit back.
        let _ = pools_for(&two, Some("limits-resize/a"));
        assert_eq!(after[0].available_permits(), 2);
    }
}
