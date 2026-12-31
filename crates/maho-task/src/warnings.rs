//! The category-unavailable warning (task-integration.md §13): when a requested category's own
//! models all lack usable credentials and the task falls back to another model, the user is told
//! once per session and category, through a UI warning and a displayed message that does not start
//! a turn.
use crate::models::CategoryUnavailable;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Mutex;

static WARNED: Mutex<Option<HashSet<(String, String)>>> = Mutex::new(None);

/// Whether `(session, category)` has not been warned about in this process yet; marks it.
pub fn first_warning(session: &str, category: &str) -> bool {
    WARNED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get_or_insert_with(HashSet::new)
        .insert((session.to_owned(), category.to_owned()))
}

/// Removes every category-warning entry recorded for `session` when it shuts down.
pub fn forget(session: &str) {
    if let Some(warned) = WARNED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_mut()
    {
        warned.retain(|(s, _)| s != session);
    }
}

/// The warning text: the category, the models tried in order, the providers without usable
/// credentials, and the model the task runs on.
pub fn warning_text(report: &CategoryUnavailable) -> String {
    let used = report
        .used_model
        .as_deref()
        .unwrap_or("the child's default model");
    let mut text = format!(
        "Category \"{}\" has no usable model: tried {}.",
        report.category,
        report.attempted.join(", ")
    );
    if !report.missing_providers.is_empty() {
        text.push_str(&format!(
            " No usable credentials for: {}.",
            report.missing_providers.join(", ")
        ));
    }
    text.push_str(&format!(
        " The task runs on {used} instead. Sign in to one of these providers or change the category's models to stop this fallback."
    ));
    text
}

/// The message details (`category`, `attempted`, `missing_providers`, `used_model`).
pub fn warning_details(report: &CategoryUnavailable) -> Value {
    json!({
        "category": report.category,
        "attempted": report.attempted,
        "missing_providers": report.missing_providers,
        "used_model": report.used_model,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report() -> CategoryUnavailable {
        CategoryUnavailable {
            category: "quick".into(),
            attempted: vec!["x/a".into()],
            missing_providers: vec!["x".into()],
            used_model: Some("y/b".into()),
        }
    }

    /// task-integration.md §13 tests 1 and 2: the facts are in the text and details; a second
    /// request in the same session is not warned again, another session is.
    #[test]
    fn warns_once_per_session_and_category() {
        let text = warning_text(&report());
        for fact in ["quick", "x/a", "x", "y/b"] {
            assert!(text.contains(fact), "{fact}: {text}");
        }
        let details = warning_details(&report());
        assert_eq!(details["category"], "quick");
        assert_eq!(details["missing_providers"], json!(["x"]));
        assert_eq!(details["used_model"], "y/b");
        assert!(first_warning("warn-session-1", "quick"));
        assert!(!first_warning("warn-session-1", "quick"));
        assert!(first_warning("warn-session-1", "deep"));
        assert!(first_warning("warn-session-2", "quick"));
    }
}
