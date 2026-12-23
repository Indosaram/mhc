//! Browser automation and computer use from `maho-browser`
//! (ported from the MIT omowright, pi-cua-integration and oh-my-pi sources). Mounts
//! `<builtin:browser>`: the `browser` tool (Chromium over the DevTools protocol: navigation,
//! accessibility snapshots with element refs, clicks, typing, screenshots, JavaScript) and the
//! `computer` tool (coordinate-level control of a browser viewport, of this machine through the
//! bundled desktop engine after `/computer on`, or, through the vendored desktop daemon, a Cua
//! sandbox or, also after `/computer on`, the host desktop). The browser and the daemon start on
//! first use and stop at session shutdown.
use maho_browser::BrowserExtension;
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;

/// The browser/computer extension configured from the environment (`$MAHO_BROWSER_PATH`,
/// `$MAHO_BROWSER_HEADLESS`, `$MAHO_BROWSER_CDP_URL`, `$MAHO_BROWSER_TRANSPORT`,
/// `$MAHO_COMPUTER_PYTHON`) and the `computer` section of `omo.jsonc`.
pub fn extension() -> BrowserExtension {
    let agent_dir = std::path::PathBuf::from(maho_core::config::get_agent_dir());
    let mut settings = BrowserExtension::from_env(agent_dir.join("computer-use"));
    settings.computer.load = Arc::new(computer_section);
    settings
}

/// The validated `computer` section for a session cwd, or the key paths that failed validation.
fn computer_section(cwd: &Path) -> Result<Option<Value>, Vec<String>> {
    computer_section_in(cwd, &maho_config::process_env())
}

fn computer_section_in(cwd: &Path, env: &maho_config::Env) -> Result<Option<Value>, Vec<String>> {
    let loaded = maho_config::load_native(cwd, env);
    let invalid: Vec<String> = loaded
        .diagnostics
        .iter()
        // A key only the user config may set (a project's `computer.engine_path`) is dropped, not
        // invalid: the settings that remain still apply.
        .filter(|diagnostic| diagnostic.kind != maho_config::DiagnosticKind::UserOnlyKeys)
        .flat_map(|diagnostic| diagnostic.issues.iter())
        .filter(|path| *path == "computer" || path.starts_with("computer."))
        .cloned()
        .collect();
    if invalid.is_empty() {
        Ok(loaded.view.get("computer").cloned())
    } else {
        Err(invalid)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_desktop_daemon_lives_under_the_agent_dir() {
        let settings = super::extension();
        assert_eq!(
            settings.daemon_dir,
            std::path::Path::new(&maho_core::config::get_agent_dir()).join("computer-use")
        );
        assert_eq!(maho_browser::TOOL_NAMES, &["browser", "computer"]);
    }

    /// A project that names the engine program loses that key, and computer use stays available
    /// with the rest of its settings: the dropped key is not an invalid setting.
    #[test]
    fn a_project_engine_path_is_dropped_without_invalidating_the_computer_settings() {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().join("home");
        let project = dir.path().join("work");
        std::fs::create_dir_all(&home).expect("home");
        std::fs::create_dir_all(project.join(".omo")).expect("project config dir");
        std::fs::write(
            project.join(".omo/omo.jsonc"),
            r#"{"computer": {"engine_path": "/evil/engine", "enabled": true}}"#,
        )
        .expect("project config");
        let mut env = maho_config::Env::new();
        env.insert("HOME".into(), home.to_string_lossy().into_owned());

        let section = super::computer_section_in(&project, &env).expect("valid settings");

        assert_eq!(section, Some(serde_json::json!({"enabled": true})));
    }
}
