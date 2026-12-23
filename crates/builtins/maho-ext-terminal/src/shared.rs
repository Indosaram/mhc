pub const TERMINAL_BASH_TOOL: &str = "bash";
pub const TERMINAL_OUTPUT_TOOL: &str = "bash_output";
pub const TERMINAL_KILL_TOOL: &str = "kill_bash";
pub const TERMINAL_INPUT_TOOL: &str = "bash_input";
pub const TERMINAL_RESIZE_TOOL: &str = "bash_resize";
pub const TERMINAL_MONITOR_TOOL: &str = "monitor";
pub const TERMINAL_MONITOR_STATE_EVENT: &str = "terminal_monitor_state";
pub const TERMINAL_MONITOR_ENDED_EVENT: &str = "terminal_monitor_ended";
pub const WAKE_SOURCE_STATE_EVENT: &str = "wake_source_state";
pub use maho_ext_builtin_loose::monitor_state_event::TERMINAL_BACKGROUND_AGE_EVENT;
/// Companion tools kept active beside the PTY `bash`. `bash_input` and `bash_resize` are not
/// listed: they are search-exposed and activate on their first by-name call (`senpi#4446`).
pub const TERMINAL_COMPANION_TOOLS: &[&str] = &[
    TERMINAL_OUTPUT_TOOL,
    TERMINAL_KILL_TOOL,
    TERMINAL_MONITOR_TOOL,
];
pub const DEFAULT_COLS: u16 = 120;
pub const DEFAULT_ROWS: u16 = 40;
pub const DEFAULT_SCROLLBACK: usize = 10_000;
pub const DEFAULT_MAX_SESSIONS: usize = 32;
/// Upper bound on decoded output retained per session for delta reads and `view:"log"`.
pub const MAX_SESSION_OUTPUT_CHARS: usize = 1_000_000;
/// Grace window used to capture a background command's early output before returning its id.
pub const BACKGROUND_START_GRACE_MS: u64 = 250;
/// Restore-context environment handed to monitor commands. `ID` and `STATE_DIR` are set on every
/// spawn of a persistent watch (ID alone for ephemeral ones); `RESTORED` and `DOWNTIME_MS` only on
/// the re-spawn after a restart, where the downtime is an upper bound, never an exact gap.
pub const MONITOR_ENV_ID: &str = "SENPI_MONITOR_ID";
pub const MONITOR_ENV_STATE_DIR: &str = "SENPI_MONITOR_STATE_DIR";
pub const MONITOR_ENV_RESTORED: &str = "SENPI_MONITOR_RESTORED";
pub const MONITOR_ENV_DOWNTIME_MS: &str = "SENPI_MONITOR_DOWNTIME_MS";
/// After a foreground session has been killed (abort or timeout), how long to keep waiting for its
/// exit to settle before releasing the tool anyway: a surviving descendant that holds the PTY open
/// (or a kill that never lands) must not keep the agent blocked forever.
pub const KILLED_SESSION_EXIT_GRACE_MS: u64 = 5000;
/// Upstream `RESTORE_GRACE_MS`: a restored command watch counts as restored only if it is still
/// running when this window closes; an exit inside it is `completed` (0) or `lost` (non-zero).
pub const RESTORE_GRACE_MS: u64 = 2_000;
/// Absolute lifetime of a durable monitor, measured from its registration. It is a deadline, never a
/// sliding window: neither a restore nor a rearm extends it.
pub const DURABLE_MONITOR_EXPIRY_MS: u64 = 7 * 24 * 60 * 60 * 1000;
/// Width of a durable command watch's rolling fire window: the persisted count of matched lines it
/// delivered inside the current window. It is a statistic only; nothing mutes on it.
pub const FIRE_BUDGET_WINDOW_MS: u64 = 24 * 60 * 60 * 1000;
/// Wake pacing of a persistent command watch: average wakes an hour (and burst size); extra lines batch.
pub const DEFAULT_MONITOR_WAKES_PER_HOUR: usize = 12;
/// Runaway guard: matched lines a minute that count as a flood minute...
pub const DEFAULT_MONITOR_RUNAWAY_LINES_PER_MINUTE: usize = 120;
/// ...for this many consecutive minutes pauses the watch until it is re-armed.
pub const DEFAULT_MONITOR_RUNAWAY_MINUTES: usize = 5;
/// One per-monitor overflow file grows to this size before it rotates to a single `.1` copy.
pub const MONITOR_OVERFLOW_FILE_MAX_BYTES: u64 = 4 * 1024 * 1024;
/// Machine-consumed prefix of the runaway pause summary: a pause, not a completion.
pub const RUNAWAY_PAUSE_SUMMARY_PREFIX: &str = "paused: runaway output";

pub fn runaway_pause_summary(bash_id: &str, lines_per_minute: usize, minutes: usize) -> String {
    format!(
        "{RUNAWAY_PAUSE_SUMMARY_PREFIX} (more than {lines_per_minute} matched lines a minute for {minutes} minute{}); later lines stay in bash_output. Resume with monitor({{ action: \"rearm\", bash_id: \"{bash_id}\" }}).",
        if minutes == 1 { "" } else { "s" }
    )
}
/// Non-interactive environment for foreground one-shot commands: cooperative tools (`gh`, `git`,
/// pagers, color libs) skip spinners and colors at the source, `GIT_EDITOR=true` makes an editor-less
/// `git commit` abort instead of parking the PTY in an editor, and `GIT_TERMINAL_PROMPT=0` makes git
/// fail fast instead of prompting for credentials nobody can type. Background sessions keep the
/// user's real TERM and git settings for interactive apps.
pub const FOREGROUND_ENV_OVERRIDES: &[(&str, &str)] = &[
    ("NO_COLOR", "1"),
    ("TERM", "dumb"),
    ("COLORTERM", ""),
    ("PAGER", "cat"),
    ("GIT_PAGER", "cat"),
    ("GH_PAGER", "cat"),
    ("GIT_EDITOR", "true"),
    ("GIT_TERMINAL_PROMPT", "0"),
];

/// Resolve a single named key to its PTY byte sequence, or `None` when unknown. A single printable
/// character passes through verbatim.
pub fn resolve_key_sequence(key: &str) -> Option<&str> {
    let normalized = key.trim().to_lowercase();
    match normalized.as_str() {
        "enter" | "return" => Some("\r"),
        "tab" => Some("\t"),
        "escape" | "esc" => Some("\x1b"),
        "space" => Some(" "),
        "backspace" => Some("\x7f"),
        "delete" => Some("\x1b[3~"),
        "up" => Some("\x1b[A"),
        "down" => Some("\x1b[B"),
        "right" => Some("\x1b[C"),
        "left" => Some("\x1b[D"),
        "home" => Some("\x1b[H"),
        "end" => Some("\x1b[F"),
        "pageup" => Some("\x1b[5~"),
        "pagedown" => Some("\x1b[6~"),
        "ctrl+c" => Some("\x03"),
        "ctrl+d" => Some("\x04"),
        "ctrl+z" => Some("\x1a"),
        "ctrl+l" => Some("\x0c"),
        "ctrl+u" => Some("\x15"),
        "ctrl+a" => Some("\x01"),
        "ctrl+e" => Some("\x05"),
        "ctrl+\\" => Some("\x1c"),
        _ if normalized.chars().count() == 1 => Some(key),
        _ => None,
    }
}

/// A PTY-ready payload built from named keys, with the keys that did not resolve.
#[derive(Debug, PartialEq, Eq)]
pub struct EncodedKeys {
    pub data: String,
    pub unknown: Vec<String>,
}

/// Build a PTY-ready payload from a list of named keys, returning the unknown keys too.
pub fn encode_keys(keys: &[String]) -> EncodedKeys {
    let mut result = EncodedKeys {
        data: String::new(),
        unknown: Vec::new(),
    };
    for key in keys {
        match resolve_key_sequence(key) {
            Some(sequence) => result.data.push_str(sequence),
            None => result.unknown.push(key.clone()),
        }
    }
    result
}

/// Compile a user-supplied regex, tolerating an invalid pattern by returning `None`.
pub fn safe_reg_exp(pattern: &str) -> Option<fancy_regex::Regex> {
    fancy_regex::Regex::new(pattern).ok()
}

#[cfg(test)]
pub fn test_sh_options(command: &str) -> maho_pty::PtySessionOptions {
    crate::tools::spawn::command_options(command, None, &crate::settings::ShellPolicy::default())
        .expect("test shell")
        .options
}

/// A command whose shell exits only after a `setsid` child, which keeps its terminal open, wrote its
/// pid to `pid_file`.
#[cfg(all(test, target_os = "linux"))]
pub fn detached_holder_command(dir: &std::path::Path, pid_file: &std::path::Path) -> String {
    let ready = dir.join("holder.ready");
    let (ready, pid_file) = (ready.display(), pid_file.display());
    format!(
        "mkfifo '{ready}'; setsid sh -c 'echo holder ready; echo $$ > \"$1\"; echo > \"$2\"; exec sleep 300' sh '{pid_file}' '{ready}' & read -r _ < '{ready}'; exit 0"
    )
}

/// Kill the process whose pid `pid_file` names. Fails when it is not running.
#[cfg(all(test, target_os = "linux"))]
pub fn kill_recorded_pid(pid_file: &std::path::Path) -> std::io::Result<()> {
    let pid = std::fs::read_to_string(pid_file)?
        .trim()
        .parse()
        .map_err(std::io::Error::other)?;
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(pid),
        nix::sys::signal::Signal::SIGKILL,
    )?;
    Ok(())
}

/// Default settings over an environment that also holds a fake secret, `MAHO_FAKE_TOKEN=leaked`.
#[cfg(test)]
pub fn test_secret_policy() -> crate::settings::ShellPolicy {
    crate::settings::ShellPolicy {
        shell_env: std::sync::Arc::new(|| {
            let mut env = maho_core::utils::shell::get_shell_env();
            env.insert("MAHO_FAKE_TOKEN".to_owned(), "leaked".to_owned());
            env
        }),
        ..Default::default()
    }
}

/// A project that commands are confined to, next to a folder they must not write to.
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub struct TestSandbox {
    _root: tempfile::TempDir,
    pub project: std::path::PathBuf,
    outside: std::path::PathBuf,
    pub policy: crate::settings::ShellPolicy,
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
impl TestSandbox {
    /// `None` where the sandbox tool is missing, except on CI, as in maho-tools' `tests/sandbox.rs`.
    pub fn new() -> Option<Self> {
        let tool = if cfg!(target_os = "linux") {
            "bwrap"
        } else {
            "/usr/bin/sandbox-exec"
        };
        if maho_tools::bash_sandbox::find_in_path(tool).is_none() {
            assert!(
                std::env::var("MHC_REQUIRE_SANDBOX_TEST").as_deref() != Ok("1"),
                "{tool} is required for sandbox tests (MHC_REQUIRE_SANDBOX_TEST=1)"
            );
            return None;
        }
        // Not under /tmp: bwrap replaces it, so the outside folder would vanish, not refuse.
        let base =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../target/test-tmp");
        std::fs::create_dir_all(&base).expect("test base");
        let root = tempfile::tempdir_in(&base).expect("test root");
        let path = std::fs::canonicalize(root.path()).expect("canonical root");
        let (project, outside) = (path.join("project"), path.join("outside"));
        std::fs::create_dir(&project).expect("project");
        std::fs::create_dir(&outside).expect("outside");
        Some(Self {
            _root: root,
            project,
            outside,
            policy: crate::settings::ShellPolicy {
                sandbox: maho_tools::bash_sandbox::BashSandboxMode::Required,
                agent_dir: Some(path.join("agent")),
                ..Default::default()
            },
        })
    }

    /// Writes one file into the project and one outside it.
    pub fn command(&self) -> String {
        format!(
            "echo x > inside; echo x > '{}/probe'",
            self.outside.display()
        )
    }

    /// Checks what [`command`](Self::command) could write, and makes the project ready for the next.
    pub fn assert_confined(&self) {
        std::fs::remove_file(self.project.join("inside")).expect("a write in the project works");
        assert!(!self.outside.join("probe").exists());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_keys_and_unicode_passthrough() {
        assert_eq!(resolve_key_sequence(" ENTER "), Some("\r"));
        assert_eq!(resolve_key_sequence("ctrl+c"), Some("\x03"));
        assert_eq!(resolve_key_sequence(" A "), Some(" A "));
        assert_eq!(resolve_key_sequence("\u{1f600}"), Some("\u{1f600}"));
        assert_eq!(resolve_key_sequence(""), None);
        assert_eq!(resolve_key_sequence("unknown"), None);
    }

    #[test]
    fn encoding_preserves_key_order_and_unknowns() {
        let keys = ["A", "enter", "bad-key", "ctrl+d"].map(str::to_owned);
        assert_eq!(
            encode_keys(&keys),
            EncodedKeys {
                data: "A\r\x04".to_owned(),
                unknown: vec!["bad-key".to_owned()]
            }
        );
    }

    #[test]
    fn runaway_summary_pluralizes_minutes_and_names_the_rearm_call() {
        assert_eq!(
            runaway_pause_summary("bash_1", 120, 5),
            "paused: runaway output (more than 120 matched lines a minute for 5 minutes); later lines stay in bash_output. Resume with monitor({ action: \"rearm\", bash_id: \"bash_1\" })."
        );
        assert!(runaway_pause_summary("b", 1, 1).contains("for 1 minute)"));
        assert!(runaway_pause_summary("b", 1, 2).starts_with(RUNAWAY_PAUSE_SUMMARY_PREFIX));
    }

    #[test]
    fn shared_constants_keep_their_upstream_values() {
        assert_eq!(
            TERMINAL_COMPANION_TOOLS,
            ["bash_output", "kill_bash", "monitor"]
        );
        assert_eq!(
            (
                DEFAULT_COLS,
                DEFAULT_ROWS,
                DEFAULT_SCROLLBACK,
                DEFAULT_MAX_SESSIONS
            ),
            (120, 40, 10_000, 32)
        );
        assert_eq!(MAX_SESSION_OUTPUT_CHARS, 1_000_000);
        assert_eq!(
            (
                BACKGROUND_START_GRACE_MS,
                RESTORE_GRACE_MS,
                KILLED_SESSION_EXIT_GRACE_MS
            ),
            (250, 2_000, 5_000)
        );
        assert_eq!(DURABLE_MONITOR_EXPIRY_MS, 604_800_000);
        assert_eq!(FIRE_BUDGET_WINDOW_MS, 86_400_000);
        assert_eq!(
            [
                MONITOR_ENV_ID,
                MONITOR_ENV_STATE_DIR,
                MONITOR_ENV_RESTORED,
                MONITOR_ENV_DOWNTIME_MS
            ],
            [
                "SENPI_MONITOR_ID",
                "SENPI_MONITOR_STATE_DIR",
                "SENPI_MONITOR_RESTORED",
                "SENPI_MONITOR_DOWNTIME_MS"
            ]
        );
        assert_eq!(MONITOR_OVERFLOW_FILE_MAX_BYTES, 4 * 1024 * 1024);
        assert_eq!(
            FOREGROUND_ENV_OVERRIDES
                .iter()
                .copied()
                .collect::<std::collections::BTreeMap<_, _>>(),
            std::collections::BTreeMap::from([
                ("COLORTERM", ""),
                ("GH_PAGER", "cat"),
                ("GIT_EDITOR", "true"),
                ("GIT_PAGER", "cat"),
                ("GIT_TERMINAL_PROMPT", "0"),
                ("NO_COLOR", "1"),
                ("PAGER", "cat"),
                ("TERM", "dumb"),
            ])
        );
    }

    #[test]
    fn settings_defaults_come_from_the_shared_constants() {
        let defaults = crate::settings::TERMINAL_SETTINGS_DEFAULTS;
        assert_eq!(defaults.default_cols, f64::from(DEFAULT_COLS));
        assert_eq!(defaults.default_rows, f64::from(DEFAULT_ROWS));
        assert_eq!(defaults.scrollback, DEFAULT_SCROLLBACK as f64);
        assert_eq!(defaults.max_sessions, DEFAULT_MAX_SESSIONS as f64);
    }

    #[test]
    fn invalid_regex_is_absent() {
        assert!(safe_reg_exp("(").is_none());
        assert!(safe_reg_exp("^ready$").is_some());
    }
}
