use maho_tools::bash::ShellEnvProvider;
use maho_tools::bash_sandbox::BashSandboxMode;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// Finds a program by name.
pub type ToolFinder = Arc<dyn Fn(&str) -> Option<PathBuf> + Send + Sync>;

/// How every command the model starts is launched: bash, background bash, monitors, restored
/// monitors and the tool child all take the shell, the environment and the sandbox from here.
#[derive(Clone)]
pub struct ShellPolicy {
    /// Why the settings could not be loaded. No command runs then: it could be one that
    /// `bashSandbox: "required"` was meant to confine.
    pub load_error: Option<String>,
    /// `shellPath`: the shell to use instead of the detected one.
    pub shell_path: Option<String>,
    /// SAFETY-DIVERGENCE(terminal/tools/spawn.ts): variables with secret-looking names are removed
    /// except these (`bashEnvPassthrough`, `SD-2`); `None` keeps all (`bashEnvScrub: false`).
    pub env_passthrough: Option<Vec<String>>,
    /// SAFETY-DIVERGENCE(terminal/tools/spawn.ts): opt-in write confinement (`bashSandbox`, `SD-10`).
    pub sandbox: BashSandboxMode,
    /// Holds the sandbox's private temp dir and the agent directories it keeps writable.
    pub agent_dir: Option<PathBuf>,
    /// Names the sandbox's private temp dir.
    pub session_id: String,
    /// Set once the user was told that `bashSandbox: "auto"` found no sandbox.
    pub sandbox_warned: Arc<AtomicBool>,
    /// The environment commands start from, before scrubbing.
    pub shell_env: ShellEnvProvider,
    /// Finds the sandbox tool.
    pub find_tool: ToolFinder,
}

impl Default for ShellPolicy {
    fn default() -> Self {
        Self {
            load_error: None,
            shell_path: None,
            env_passthrough: Some(Vec::new()),
            sandbox: BashSandboxMode::Off,
            agent_dir: None,
            session_id: "default".to_owned(),
            sandbox_warned: Arc::default(),
            shell_env: Arc::new(maho_core::utils::shell::get_shell_env),
            find_tool: Arc::new(maho_tools::bash_sandbox::find_in_path),
        }
    }
}

impl ShellPolicy {
    pub fn scrub(&self, env: &mut BTreeMap<String, String>) {
        if let Some(passthrough) = &self.env_passthrough {
            maho_tools::env_scrub::scrub_secrets(env, passthrough);
        }
    }

    /// The inherited variables that no text environment can hold, scrubbed like it.
    pub fn non_utf8_env(&self) -> Vec<(String, std::ffi::OsString)> {
        maho_tools::env_scrub::non_utf8_env(self.env_passthrough.as_deref())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeoutAction {
    Background,
    Kill,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotifyMode {
    Wake,
    NextTurn,
    Off,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MonitorDeliverySettings {
    pub coalesce_window_ms: f64,
    pub rate_limit_ms: f64,
    pub max_lines_per_injection: f64,
    pub max_chars_per_injection: f64,
    pub wake_budget: f64,
    /// Average wakes an hour (and burst size) of a persistent command watch; more lines batch.
    pub wakes_per_hour: f64,
}

/// Runaway guard of a persistent command watch: pause after this many lines a minute for this many minutes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MonitorRunawayGuard {
    pub lines_per_minute: f64,
    pub minutes: f64,
}
/// Upper bound of a wake rate (setting or per-monitor override): one wake a second on average.
pub const MAX_MONITOR_WAKES_PER_HOUR: f64 = 3600.0;

#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedTerminalSettings {
    /// `tools.bash.redactSecretsInOutput` (settings-manager `getBashRedactSecretsInOutput`), default false.
    pub redact_secrets_in_output: bool,
    pub default_cols: f64,
    pub default_rows: f64,
    pub scrollback: f64,
    pub max_sessions: f64,
    pub timeout_action: TimeoutAction,
    pub notify: NotifyMode,
    pub monitor: MonitorDeliverySettings,
    pub monitor_runaway: MonitorRunawayGuard,
    pub max_durable_monitors: Option<usize>,
    /// Age in minutes at which a background session is stopped (`senpi#6201`); `None` means never.
    pub background_auto_reap_minutes: Option<u64>,
}

pub const TERMINAL_SETTINGS_DEFAULTS: ResolvedTerminalSettings = ResolvedTerminalSettings {
    redact_secrets_in_output: false,
    default_cols: crate::shared::DEFAULT_COLS as f64,
    default_rows: crate::shared::DEFAULT_ROWS as f64,
    scrollback: crate::shared::DEFAULT_SCROLLBACK as f64,
    max_sessions: crate::shared::DEFAULT_MAX_SESSIONS as f64,
    timeout_action: TimeoutAction::Background,
    notify: NotifyMode::Wake,
    monitor: MonitorDeliverySettings {
        coalesce_window_ms: 2000.0,
        rate_limit_ms: 5000.0,
        max_lines_per_injection: 50.0,
        max_chars_per_injection: 4096.0,
        wake_budget: 5.0,
        wakes_per_hour: crate::shared::DEFAULT_MONITOR_WAKES_PER_HOUR as f64,
    },
    monitor_runaway: MonitorRunawayGuard {
        lines_per_minute: crate::shared::DEFAULT_MONITOR_RUNAWAY_LINES_PER_MINUTE as f64,
        minutes: crate::shared::DEFAULT_MONITOR_RUNAWAY_MINUTES as f64,
    },
    max_durable_monitors: None,
    background_auto_reap_minutes: None,
};

fn positive_int(value: Option<&Value>, fallback: f64, maximum: f64) -> f64 {
    value
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 1.0)
        .map(|v| v.trunc().min(maximum))
        .unwrap_or(fallback)
}

fn non_negative_int(value: Option<&Value>, fallback: f64) -> f64 {
    value
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(f64::trunc)
        .unwrap_or(fallback)
}

/// A whole number of minutes >= 1 turns auto-reap on; anything else leaves it off.
fn auto_reap_minutes(value: Option<&Value>) -> Option<u64> {
    value
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 1.0)
        .map(|v| v.trunc() as u64)
}

pub fn resolve_terminal_settings(raw: Option<&Value>) -> ResolvedTerminalSettings {
    let Some(raw) = raw else {
        return TERMINAL_SETTINGS_DEFAULTS;
    };
    const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
    let defaults = &TERMINAL_SETTINGS_DEFAULTS;
    ResolvedTerminalSettings {
        redact_secrets_in_output: defaults.redact_secrets_in_output,
        default_cols: positive_int(
            raw.get("defaultCols"),
            defaults.default_cols,
            MAX_SAFE_INTEGER,
        ),
        default_rows: positive_int(
            raw.get("defaultRows"),
            defaults.default_rows,
            MAX_SAFE_INTEGER,
        ),
        scrollback: non_negative_int(raw.get("scrollback"), defaults.scrollback),
        max_sessions: positive_int(
            raw.get("maxSessions"),
            defaults.max_sessions,
            MAX_SAFE_INTEGER,
        ),
        timeout_action: match raw.get("timeoutAction").and_then(Value::as_str) {
            Some("kill") => TimeoutAction::Kill,
            _ => TimeoutAction::Background,
        },
        notify: match raw.get("notify").and_then(Value::as_str) {
            Some("next-turn") => NotifyMode::NextTurn,
            Some("off") => NotifyMode::Off,
            _ => NotifyMode::Wake,
        },
        monitor: MonitorDeliverySettings {
            coalesce_window_ms: positive_int(
                raw.get("monitorCoalesceWindowMs"),
                defaults.monitor.coalesce_window_ms,
                60_000.0,
            ),
            rate_limit_ms: positive_int(
                raw.get("monitorRateLimitMs"),
                defaults.monitor.rate_limit_ms,
                3_600_000.0,
            ),
            max_lines_per_injection: positive_int(
                raw.get("monitorMaxLinesPerInjection"),
                defaults.monitor.max_lines_per_injection,
                200.0,
            ),
            max_chars_per_injection: positive_int(
                raw.get("monitorMaxCharsPerInjection"),
                defaults.monitor.max_chars_per_injection,
                16_384.0,
            ),
            wake_budget: positive_int(
                raw.get("monitorWakeBudget"),
                defaults.monitor.wake_budget,
                100.0,
            ),
            wakes_per_hour: positive_int(
                raw.get("monitorWakesPerHour"),
                defaults.monitor.wakes_per_hour,
                MAX_MONITOR_WAKES_PER_HOUR,
            ),
        },
        monitor_runaway: MonitorRunawayGuard {
            lines_per_minute: positive_int(
                raw.get("monitorRunawayLinesPerMinute"),
                defaults.monitor_runaway.lines_per_minute,
                MAX_SAFE_INTEGER,
            ),
            minutes: positive_int(
                raw.get("monitorRunawayMinutes"),
                defaults.monitor_runaway.minutes,
                1440.0,
            ),
        },
        max_durable_monitors: raw
            .get("maxDurableMonitors")
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite() && *value >= 1.0)
            .map(|value| value.trunc() as usize),
        background_auto_reap_minutes: auto_reap_minutes(raw.get("backgroundAutoReapMinutes")),
    }
}

pub fn load_terminal_settings(
    global: Option<&Value>,
    project: Option<&Value>,
) -> ResolvedTerminalSettings {
    let mut merged = serde_json::Map::new();
    for layer in [global, project].into_iter().flatten() {
        if let Some(layer) = layer.as_object() {
            merged.extend(layer.clone());
        }
    }
    resolve_terminal_settings(Some(&Value::Object(merged)))
}

pub fn load_session_settings(
    ctx: &maho_ext_api::types::ExtensionContext,
) -> (ResolvedTerminalSettings, ShellPolicy) {
    session_settings(
        &ctx.cwd,
        &ctx.agent_dir,
        ctx.session_manager.session_id(),
        ctx.is_project_trusted(),
        maho_support::home_dir(),
    )
}

fn session_settings(
    cwd: &Path,
    agent_dir: &Path,
    session_id: &str,
    project_trusted: bool,
    home: Option<PathBuf>,
) -> (ResolvedTerminalSettings, ShellPolicy) {
    let Some(home) = home else {
        let policy = ShellPolicy {
            load_error: Some("no home directory was found".to_owned()),
            ..Default::default()
        };
        return (TERMINAL_SETTINGS_DEFAULTS, policy);
    };
    let settings = maho_core::settings_manager::SettingsManager::create(
        &cwd.to_string_lossy(),
        &agent_dir.to_string_lossy(),
        &home.to_string_lossy(),
        project_trusted,
    );
    (
        load_manager_terminal_settings(&settings),
        load_shell_policy(&settings, agent_dir, session_id),
    )
}

pub fn load_shell_policy(
    settings: &maho_core::settings_manager::SettingsManager,
    agent_dir: &Path,
    session_id: &str,
) -> ShellPolicy {
    let load_error = settings.errors().first().map(|error| {
        let path = error.path.as_deref().unwrap_or("settings");
        format!("{path}: {}", error.error)
    });
    ShellPolicy {
        load_error,
        shell_path: settings.get_shell_path(),
        env_passthrough: settings.get_bash_env_scrub_passthrough(),
        sandbox: settings.get_bash_sandbox(),
        agent_dir: Some(agent_dir.to_path_buf()),
        session_id: session_id.to_owned(),
        ..Default::default()
    }
}

/// Read `reducedMotion` from merged settings layers (`project` overrides `global`); defaults to `false`.
pub fn load_reduced_motion(ctx: &maho_ext_api::types::ExtensionContext) -> bool {
    let Some(home) = maho_support::home_dir() else {
        return false;
    };
    let settings = maho_core::settings_manager::SettingsManager::create(
        &ctx.cwd.to_string_lossy(),
        &ctx.agent_dir.to_string_lossy(),
        &home.to_string_lossy(),
        ctx.is_project_trusted(),
    );
    settings
        .get_project()
        .get("reducedMotion")
        .and_then(Value::as_bool)
        .or_else(|| {
            settings
                .get_global()
                .get("reducedMotion")
                .and_then(Value::as_bool)
        })
        .unwrap_or(false)
}

/// Upstream `loadTerminalSettings(settingsManager)`: the merged `terminal` block plus the bash
/// tool's opt-in `redactSecretsInOutput`.
pub fn load_manager_terminal_settings(
    settings: &maho_core::settings_manager::SettingsManager,
) -> ResolvedTerminalSettings {
    ResolvedTerminalSettings {
        redact_secrets_in_output: settings.get_bash_redact_secrets_in_output(),
        ..load_terminal_settings(
            settings.get_global().get("terminal"),
            settings.get_project().get("terminal"),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// terminal-output-redaction.test.ts "loads the opt-in setting and defaults to off".
    #[test]
    fn loads_the_redaction_opt_in_and_defaults_to_off() {
        use maho_core::settings_manager::SettingsManager;
        let settings = |value: Value| value.as_object().cloned().unwrap_or_default();
        assert!(
            !load_manager_terminal_settings(&SettingsManager::in_memory(settings(json!({})), true))
                .redact_secrets_in_output
        );
        assert!(
            load_manager_terminal_settings(&SettingsManager::in_memory(
                settings(json!({"tools":{"bash":{"redactSecretsInOutput":true}}})),
                true
            ))
            .redact_secrets_in_output
        );
        const {
            assert!(!TERMINAL_SETTINGS_DEFAULTS.redact_secrets_in_output);
        }
    }

    #[test]
    fn shell_policy_scrubs_by_default_and_reads_the_bash_settings() {
        use maho_core::settings_manager::SettingsManager;
        let policy = |value: Value| {
            let settings =
                SettingsManager::in_memory(value.as_object().cloned().unwrap_or_default(), true);
            load_shell_policy(&settings, Path::new("/agent"), "session")
        };
        let defaults = policy(json!({}));
        assert_eq!(defaults.env_passthrough, Some(Vec::new()));
        assert_eq!(defaults.sandbox, BashSandboxMode::Off);
        assert_eq!(defaults.agent_dir.as_deref(), Some(Path::new("/agent")));
        assert_eq!(defaults.session_id, "session");
        let configured = policy(json!({
            "shellPath": "/bin/zsh",
            "bashEnvPassthrough": ["GH_TOKEN"],
            "bashSandbox": "required",
        }));
        assert_eq!(configured.shell_path.as_deref(), Some("/bin/zsh"));
        assert_eq!(
            configured.env_passthrough,
            Some(vec!["GH_TOKEN".to_owned()])
        );
        assert_eq!(configured.sandbox, BashSandboxMode::Required);
        assert_eq!(policy(json!({"bashEnvScrub": false})).env_passthrough, None);
    }

    #[test]
    fn settings_that_cannot_be_loaded_refuse_every_command() {
        let root = tempfile::tempdir().expect("root");
        let agent_dir = root.path().join("agent");
        let project = root.path().join("project");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        std::fs::create_dir_all(&project).expect("project");
        let settings = agent_dir.join("settings.json");
        let launch = |home: Option<&Path>| {
            let home = home.map(Path::to_path_buf);
            let (_, policy) = session_settings(&project, &agent_dir, "session", true, home);
            crate::tools::spawn::command_options("true", Some(&project), &policy)
                .map(|_| policy.sandbox)
                .map_err(|error| error.to_string())
        };
        std::fs::write(&settings, r#"{"bashSandbox":"off"}"#).expect("settings");
        assert_eq!(launch(Some(root.path())), Ok(BashSandboxMode::Off));
        let refused = launch(None).expect_err("no home");
        assert!(refused.contains("no home directory was found"), "{refused}");
        std::fs::write(&settings, r#"{"bashSandbox":"required""#).expect("settings");
        let refused = launch(Some(root.path())).expect_err("broken settings");
        assert!(refused.starts_with("No command was run: "), "{refused}");
    }

    #[test]
    fn absent_block_fills_defaults() {
        assert_eq!(resolve_terminal_settings(None), TERMINAL_SETTINGS_DEFAULTS);
    }

    #[test]
    fn valid_values_override_invalid_values_default() {
        let result = resolve_terminal_settings(Some(
            &json!({"defaultCols":200,"maxSessions":0,"notify":"off","timeoutAction":"bogus"}),
        ));
        assert_eq!(result.default_cols, 200.0);
        assert_eq!(result.max_sessions, 32.0);
        assert_eq!(result.notify, NotifyMode::Off);
        assert_eq!(result.timeout_action, TimeoutAction::Background);
    }

    #[test]
    fn monitor_delivery_settings_are_bounded() {
        let result = resolve_terminal_settings(Some(
            &json!({"monitorCoalesceWindowMs":1200,"monitorRateLimitMs":7000,"monitorMaxLinesPerInjection":75,"monitorMaxCharsPerInjection":8000,"monitorWakeBudget":9}),
        ));
        assert_eq!(
            result.monitor,
            MonitorDeliverySettings {
                coalesce_window_ms: 1200.0,
                rate_limit_ms: 7000.0,
                max_lines_per_injection: 75.0,
                max_chars_per_injection: 8000.0,
                wake_budget: 9.0,
                wakes_per_hour: 12.0
            }
        );
        assert_eq!(
            resolve_terminal_settings(Some(&json!({"monitorMaxLinesPerInjection":0})))
                .monitor
                .max_lines_per_injection,
            50.0
        );
        assert_eq!(
            resolve_terminal_settings(Some(&json!({"monitorWakeBudget":101})))
                .monitor
                .wake_budget,
            100.0
        );
    }

    #[test]
    fn wake_pacing_and_runaway_guard_are_bounded() {
        assert_eq!(TERMINAL_SETTINGS_DEFAULTS.monitor.wakes_per_hour, 12.0);
        assert_eq!(
            TERMINAL_SETTINGS_DEFAULTS.monitor_runaway,
            MonitorRunawayGuard {
                lines_per_minute: 120.0,
                minutes: 5.0
            }
        );
        let result = resolve_terminal_settings(Some(
            &json!({"monitorWakesPerHour":99999,"monitorRunawayLinesPerMinute":300,"monitorRunawayMinutes":5000}),
        ));
        assert_eq!(result.monitor.wakes_per_hour, 3600.0);
        assert_eq!(
            result.monitor_runaway,
            MonitorRunawayGuard {
                lines_per_minute: 300.0,
                minutes: 1440.0
            }
        );
        let result = resolve_terminal_settings(Some(
            &json!({"monitorWakesPerHour":0,"monitorRunawayMinutes":0}),
        ));
        assert_eq!(result.monitor.wakes_per_hour, 12.0);
        assert_eq!(result.monitor_runaway.minutes, 5.0);
    }

    #[test]
    fn project_layer_overrides_global_and_fractions_truncate() {
        let result = load_terminal_settings(
            Some(&json!({"defaultCols":200,"scrollback":0})),
            Some(&json!({"defaultCols":123.9,"notify":"next-turn"})),
        );
        assert_eq!(result.default_cols, 123.0);
        assert_eq!(result.scrollback, 0.0);
        assert_eq!(result.notify, NotifyMode::NextTurn);
    }

    #[test]
    fn durable_monitor_cap_is_optional_and_positive_only() {
        assert_eq!(
            resolve_terminal_settings(Some(&json!({"maxDurableMonitors":3.9})))
                .max_durable_monitors,
            Some(3)
        );
        assert_eq!(
            resolve_terminal_settings(Some(&json!({"maxDurableMonitors":0}))).max_durable_monitors,
            None
        );
        assert_eq!(TERMINAL_SETTINGS_DEFAULTS.max_durable_monitors, None);
    }

    #[test]
    fn background_auto_reap_minutes_truncates_positive_whole_minutes() {
        assert_eq!(
            TERMINAL_SETTINGS_DEFAULTS.background_auto_reap_minutes,
            None
        );
        assert_eq!(
            resolve_terminal_settings(Some(&json!({"backgroundAutoReapMinutes": 15.9})))
                .background_auto_reap_minutes,
            Some(15)
        );
        for invalid in [json!(0), json!(-5), json!(0.5), json!("15"), json!(null)] {
            assert_eq!(
                resolve_terminal_settings(Some(&json!({"backgroundAutoReapMinutes": invalid})))
                    .background_auto_reap_minutes,
                None
            );
        }
    }
}
