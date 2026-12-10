//! Concurrency bounds shared by every task manager of the process (task-integration.md §16):
//! `task.global_concurrency` across all managers, and `task.provider_concurrency` /
//! `task.model_concurrency` per provider and per `provider/model` of the chosen model. They apply
//! on top of each manager's own `task.default_concurrency`.
use crate::credentials::split_model;
use crate::settings::TaskSettings;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::Semaphore;

/// One semaphore per bound and configured size, for the life of the process.
static POOLS: Mutex<Option<HashMap<String, Arc<Semaphore>>>> = Mutex::new(None);

fn pool(key: String, limit: usize) -> Arc<Semaphore> {
    let mut pools = POOLS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let pools = pools.get_or_insert_with(HashMap::new);
    // The size is part of the key: managers configured differently never resize a shared pool.
    Arc::clone(
        pools
            .entry(format!("{key}#{limit}"))
            .or_insert_with(|| Arc::new(Semaphore::new(limit))),
    )
}

/// The process-wide pools a run of `model` must hold a permit of, in acquisition order (global,
/// provider, model). A bound of 0 or a missing entry is unlimited and yields no pool.
pub(crate) fn pools_for(settings: &TaskSettings, model: Option<&str>) -> Vec<Arc<Semaphore>> {
    let mut pools = Vec::new();
    if settings.global_concurrency > 0 {
        pools.push(pool("global".to_owned(), settings.global_concurrency));
    }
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
    /// run only takes the global one.
    #[test]
    fn provider_and_model_pools() {
        let settings = TaskSettings {
            global_concurrency: 3,
            provider_concurrency: [("x".to_owned(), 1)].into(),
            model_concurrency: [("x/b".to_owned(), 2), ("z/c".to_owned(), 0)].into(),
            ..TaskSettings::default()
        };
        let first = pools_for(&settings, Some("x/a"));
        let second = pools_for(&settings, Some("x/b"));
        let other = pools_for(&settings, Some("y/c"));
        assert_eq!(first.len(), 2);
        assert_eq!(second.len(), 3);
        assert_eq!(other.len(), 1);
        assert!(Arc::ptr_eq(&first[0], &other[0]));
        assert!(Arc::ptr_eq(&first[1], &second[1]));
        assert_eq!(first[1].available_permits(), 1);
        assert_eq!(pools_for(&settings, Some("z/c")).len(), 1);
        let unlimited = TaskSettings {
            global_concurrency: 0,
            ..TaskSettings::default()
        };
        assert!(pools_for(&unlimited, Some("x/a")).is_empty());
    }
}
