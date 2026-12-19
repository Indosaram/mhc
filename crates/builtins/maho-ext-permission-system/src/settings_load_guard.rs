//! Port of senpi `permission-system/settings-load-guard.ts` (senpi#6556).

use maho_core::settings_manager::{SettingsError, SettingsManager};

/// A settings file that fails to load reads as empty settings, which would silently drop every permission
/// rule it declares, deny rules included. Failing here fails closed (senpi#2624, senpi#6556): the caller
/// records it as the setup error that refuses every tool call until the file loads.
///
/// senpi drains the manager's errors; the permission system builds its own manager per load, so reading them is
/// the same. The parse error already names its line and column (serde_json's position over the comment-stripped
/// text, which keeps the file's line breaks).
pub fn assert_permission_settings_loaded(manager: &SettingsManager) -> Result<(), String> {
    let failures = manager.errors();
    if failures.is_empty() {
        return Ok(());
    }
    Err(failures
        .iter()
        .map(describe_load_failure)
        .collect::<Vec<_>>()
        .join("\n"))
}

fn describe_load_failure(failure: &SettingsError) -> String {
    let scope = failure.scope.as_str();
    let location = failure
        .path
        .clone()
        .unwrap_or_else(|| format!("the {scope} settings"));
    format!(
        "Failed to load {scope} settings at {location}: {}. Its permission rules (deny rules included) cannot be applied, so every tool call is refused. Fix the file at that location (or move it aside), then run /reload or restart mhc.",
        failure.error
    )
}
