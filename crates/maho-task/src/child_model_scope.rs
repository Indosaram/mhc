//! Port of omo `packages/senpi-task/src/child-model-scope.ts` (omo #16712): the model scope a
//! delegated child starts with under `task.allowedProviders`.
//!
//! Children run as `mhc -p` processes, so the scope reaches the child as its `--models` list
//! ([`crate::runner::ProcessRunner::args`]); the child narrows its model selectors to it. An empty
//! scope means every model to the child, so a list that matches no available model fails closed
//! with [`ChildModelScopeEmptyError`] instead of starting the child unscoped, and so does a session
//! that cannot list its available models at all ([`ChildModelScopeUnknownError`]).

use maho_config::allowed_providers::{ALLOWED_PROVIDERS_SETTING, is_provider_allowed};

/// `task.allowedProviders` is set, and the parent has no usable model from any listed provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChildModelScopeEmptyError {
    pub allowed_providers: Vec<String>,
}

impl std::fmt::Display for ChildModelScopeEmptyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let listed = listed_providers(&self.allowed_providers);
        write!(
            f,
            "{ALLOWED_PROVIDERS_SETTING} in omo.json (allowing {listed}) matches no available model, so a delegated child would have no model scope; an empty scope means every model, so the task was refused."
        )
    }
}

impl std::error::Error for ChildModelScopeEmptyError {}

/// `task.allowedProviders` is set, but the session that starts the child has no way to list its
/// available models, so no scope can be computed. That is not a list matching none of them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChildModelScopeUnknownError {
    pub allowed_providers: Vec<String>,
}

impl std::fmt::Display for ChildModelScopeUnknownError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let listed = listed_providers(&self.allowed_providers);
        write!(
            f,
            "{ALLOWED_PROVIDERS_SETTING} in omo.json (allowing {listed}) scopes a delegated child to the models available to the session that starts it, but this session has no way to list them, so the child's model scope cannot be computed; an empty scope means every model, so the task was refused."
        )
    }
}

impl std::error::Error for ChildModelScopeUnknownError {}

/// The providers of a list as a refusal names them (`"a", "b"`), or `no provider` for an empty one.
fn listed_providers(allowed: &[String]) -> String {
    if allowed.is_empty() {
        "no provider".to_owned()
    } else {
        allowed
            .iter()
            .map(|provider| format!("\"{provider}\""))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// The model scope a delegated child starts with under `task.allowedProviders` (omo #10378): every
/// `provider/id` of the parent's `available` models (those with usable credentials) that routes to
/// a listed provider. Unset, the child keeps its own scope (`None`).
///
/// # Errors
/// [`ChildModelScopeEmptyError`] when the list matches none of the available models (an empty
/// list, a list naming no available provider, or no known available models).
pub fn child_model_scope(
    available: &[String],
    allowed: Option<&[String]>,
) -> Result<Option<Vec<String>>, ChildModelScopeEmptyError> {
    let Some(allowed) = allowed else {
        return Ok(None);
    };
    let scope: Vec<String> = available
        .iter()
        .filter(|model| is_provider_allowed(model, Some(allowed)))
        .cloned()
        .collect();
    if scope.is_empty() {
        return Err(ChildModelScopeEmptyError {
            allowed_providers: allowed.to_vec(),
        });
    }
    Ok(Some(scope))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn models(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| (*id).to_owned()).collect()
    }

    const PARENT: &[&str] = &[
        "opencodex/gpt-6",
        "opengateway/deepseek/v4",
        "opencodex/mini",
    ];

    #[test]
    fn no_list_keeps_the_childs_own_scope() {
        assert_eq!(child_model_scope(&models(PARENT), None), Ok(None));
    }

    #[test]
    fn a_list_scopes_the_child_to_every_available_model_of_a_listed_provider() {
        let allowed = models(&["opencodex"]);
        assert_eq!(
            child_model_scope(&models(PARENT), Some(&allowed)),
            Ok(Some(models(&["opencodex/gpt-6", "opencodex/mini"])))
        );
        // A gateway-style id routes to its gateway, never to the vendor it names.
        let allowed = models(&["deepseek"]);
        assert!(child_model_scope(&models(PARENT), Some(&allowed)).is_err());
    }

    #[test]
    fn a_list_matching_nothing_fails_closed_instead_of_an_unrestricted_scope() {
        for (allowed, available) in [
            (models(&[]), models(PARENT)),
            (models(&["anthropic"]), models(PARENT)),
            (models(&["opencodex"]), Vec::new()),
        ] {
            let error = child_model_scope(&available, Some(&allowed)).expect_err("empty scope");
            assert_eq!(error.allowed_providers, allowed);
            assert!(
                error.to_string().contains(ALLOWED_PROVIDERS_SETTING),
                "{error}"
            );
        }
    }
}
