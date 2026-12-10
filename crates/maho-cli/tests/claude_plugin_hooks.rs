//! docs/cleanroom/specs/claude-code-compat.md §10 / T16: the `mhc` build links `maho-ext-hooks`
//! with its `claude-plugins` feature, so installed plugins' hooks load. This crate's build sees the
//! same feature set as the binary.

use maho_ext_hooks::claude_plugins::ClaudeLocations;
use maho_ext_hooks::config_loader::{HookConfigLoaderOptions, load_hook_config_files_in};
use maho_ext_hooks::types::HookSourceScope;
use serde_json::json;
use std::path::Path;

fn write(path: &Path, value: &serde_json::Value) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    std::fs::write(path, value.to_string()).expect("write");
}

#[test]
fn installed_plugin_session_start_hooks_load_in_the_mhc_build() {
    // Given an enabled user-scope plugin whose hooks.json has a SessionStart command hook
    let root = tempfile::tempdir().expect("root");
    let base = std::path::absolute(root.path()).expect("absolute");
    let locations = ClaudeLocations {
        claude_dir: base.join("claude"),
        home: base.join("home"),
    };
    let install = base.join("installs/demo");
    write(
        &install.join(".claude-plugin/plugin.json"),
        &json!({"name": "demo"}),
    );
    write(
        &install.join("hooks/hooks.json"),
        &json!({"hooks": {"SessionStart": [{"hooks": [{"type": "command", "command": "touch marker"}]}]}}),
    );
    write(
        &locations.plugin_database_path(),
        &json!({"version": 1, "plugins": {"demo@market": {"scope": "user", "installPath": install.to_string_lossy()}}}),
    );
    let cwd = base.join("project");
    std::fs::create_dir_all(&cwd).expect("cwd");

    // When hook configuration loads
    let parsed = load_hook_config_files_in(
        &HookConfigLoaderOptions {
            cwd: cwd.to_string_lossy().into_owned(),
            agent_dir: base.join("agent").to_string_lossy().into_owned(),
            ..Default::default()
        },
        &locations,
    );

    // Then the plugin's hook is an executable handler from a plugin source
    assert!(
        parsed
            .executable_handlers
            .iter()
            .any(|handler| handler.source.scope == HookSourceScope::Plugin),
        "{:?}",
        parsed.diagnostics
    );
}
