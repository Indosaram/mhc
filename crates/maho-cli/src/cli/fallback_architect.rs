//! The fallback-architect extension of `maho-model-select`, wired to this build's configuration
//! view and task-category resolver (spec profile-config-onboarding.md §5.2), with its records going
//! to the session log.

use maho_ext_api::ExtensionContext;
use maho_model_select::fallback_architect::{ArchitectStatus, FallbackArchitectExtension};
use serde_json::Value;
use std::sync::Arc;

const CATEGORY: &str = "architect";

/// The extension with the `architect` probe and the session-log writer.
pub fn extension() -> FallbackArchitectExtension {
    FallbackArchitectExtension {
        architect: Some(Arc::new(|ctx: &ExtensionContext| {
            let loaded = maho_config::load_native(&ctx.cwd, &maho_config::process_env());
            let available: Vec<String> = ctx
                .model_registry
                .get_available()
                .iter()
                .map(|model| format!("{}/{}", model.provider, model.id))
                .collect();
            architect_status(Some(&loaded.view), &available)
        })),
        log: Some(Arc::new(|event, record| {
            maho_core::session_log::SessionLogger::create(
                Some(&maho_core::config::get_agent_dir()),
                Default::default(),
            )
            .info(event, Some(record));
        })),
    }
}

/// Available when the configuration names `categories.architect` without `disable: true`, or,
/// when it does not name it, when the task layer resolves a category of that name to a model.
pub fn architect_status(view: Option<&Value>, available: &[String]) -> ArchitectStatus {
    let configured = view
        .and_then(|view| view.get("categories"))
        .and_then(|categories| categories.get(CATEGORY));
    if configured.is_some_and(|fields| fields.get("disable") == Some(&Value::Bool(true))) {
        return ArchitectStatus::Unavailable;
    }
    let model = maho_task::bundled_agents()
        .into_iter()
        .next()
        .and_then(|agent| {
            maho_task::choose_model(
                &agent,
                &maho_task::ModelRequest {
                    explicit_model: None,
                    category: Some(CATEGORY),
                },
                &maho_task::ModelContext {
                    view,
                    available,
                    parent_model: None,
                },
            )
            .ok()
            .and_then(|choice| choice.model)
        });
    match (configured, model) {
        (Some(_), model) => ArchitectStatus::Available { model },
        (None, Some(model)) => ArchitectStatus::Available { model: Some(model) },
        (None, None) => ArchitectStatus::Unavailable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn given_configured_architect_when_probed_then_available_with_its_model() {
        let view = json!({"categories": {"architect": {"model": "anthropic/claude-fable-5-5"}}});
        assert_eq!(
            architect_status(Some(&view), &["anthropic/claude-fable-5-5".to_owned()]),
            ArchitectStatus::Available {
                model: Some("anthropic/claude-fable-5-5".into())
            }
        );
    }

    #[test]
    fn given_disabled_or_missing_architect_when_probed_then_unavailable() {
        let disabled = json!({"categories": {"architect": {"model": "x/y", "disable": true}}});
        assert_eq!(
            architect_status(Some(&disabled), &[]),
            ArchitectStatus::Unavailable
        );
        assert_eq!(
            architect_status(Some(&json!({})), &[]),
            ArchitectStatus::Unavailable
        );
    }
}
