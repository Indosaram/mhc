//! Browser automation and computer use from `maho-browser`
//! (ported from the MIT omowright, pi-cua-integration and oh-my-pi sources). Mounts
//! `<builtin:browser>`: the `browser` tool (Chromium over the DevTools protocol: navigation,
//! accessibility snapshots with element refs, clicks, typing, screenshots, JavaScript) and the
//! `computer` tool (coordinate-level control of a browser viewport, of this machine through the
//! bundled desktop engine after `/computer on`, or, through the vendored desktop daemon, the host
//! desktop or a Cua sandbox). The browser and the daemon start on first use and stop at session
//! shutdown.
use maho_browser::BrowserExtension;
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;

/// The browser/computer extension configured from the environment (`$MAHO_BROWSER_PATH`,
/// `$MAHO_BROWSER_HEADLESS`, `$MAHO_BROWSER_CDP_URL`, `$MAHO_BROWSER_TRANSPORT`,
/// `$MAHO_COMPUTER_PYTHON`) and the `computer` section of `omo.jsonc`.
pub fn extension() -> BrowserExtension {
    let mut settings = BrowserExtension::from_env();
    settings.daemon_dir =
        std::path::PathBuf::from(maho_core::config::get_agent_dir()).join("computer-use");
    settings.computer.load = Arc::new(computer_section);
    settings
}

/// The validated `computer` section for a session cwd, or the key paths that failed validation.
fn computer_section(cwd: &Path) -> Result<Option<Value>, Vec<String>> {
    let loaded = maho_config::load_native(cwd, &maho_config::process_env());
    let invalid: Vec<String> = loaded
        .diagnostics
        .iter()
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
        assert!(settings.daemon_dir.ends_with("computer-use"));
        assert_eq!(maho_browser::TOOL_NAMES, &["browser", "computer"]);
    }
}
