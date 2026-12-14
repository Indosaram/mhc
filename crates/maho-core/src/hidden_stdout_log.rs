//! Port of senpi packages/coding-agent/src/core/hidden-stdout-log.ts.

use std::io::Write;
use std::path::Path;

use chrono::{SecondsFormat, Utc};

use crate::config::get_debug_log_path;
use crate::log_file_rotation::rotate_log_if_needed;
use crate::sensitive_output::redact_sensitive_output;

/// DIVERGENCE(senpi hidden-stdout-log.ts): upstream appends to the debug log forever (112 MB seen
/// in the field). An entry that would pass this size moves the log to `<log>.1` first, the way the
/// session, config-reload and MCP logs rotate.
const MAX_DEBUG_LOG_BYTES: u64 = 5 * 1024 * 1024;

/// senpi `appendDebugLogEntry(header, text)`.
pub fn append_debug_log_entry(header: &str, text: &str) {
    append_debug_log_entry_to(Path::new(&get_debug_log_path()), header, text);
}

/// [`append_debug_log_entry`] into the debug log at `debug_log_path`.
pub fn append_debug_log_entry_to(debug_log_path: &Path, header: &str, text: &str) {
    append_debug_log_entry_capped(debug_log_path, header, text, MAX_DEBUG_LOG_BYTES);
}

fn append_debug_log_entry_capped(debug_log_path: &Path, header: &str, text: &str, max_bytes: u64) {
    let prefix = format!(
        "[{}] {header}\n",
        Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
    );
    let redacted = redact_sensitive_output(text);
    let suffix = if redacted.ends_with('\n') { "" } else { "\n" };
    let entry = format!("{prefix}{redacted}{suffix}");
    if let Some(parent) = debug_log_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    // Best effort like the rest of this writer: a failed rotation must not lose the entry.
    let _ = rotate_log_if_needed(
        &debug_log_path.to_string_lossy(),
        entry.len() as u64,
        max_bytes,
    );
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(debug_log_path)
    {
        let _ = file.write_all(entry.as_bytes());
    }
    set_private_mode(debug_log_path);
}

#[cfg(unix)]
fn set_private_mode(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn set_private_mode(_path: &Path) {}

/// Records a debug-level note in the brand debug log.
pub fn append_debug_note(text: &str) {
    append_debug_log_entry("debug", text);
}

pub fn append_hidden_tui_stdout(text: &str) {
    if text.is_empty() {
        return;
    }
    append_debug_log_entry("hidden stdout while TUI active", text);
}

/// Records a fatal uncaught crash in the brand debug log. Callers invoke this BEFORE the terminal
/// handoff and swallow any failure: writing telemetry may never alter the crash path.
pub fn append_uncaught_crash_log(origin: &str, error: &str) {
    append_debug_log_entry(
        &format!("uncaught crash ({origin})"),
        &describe_crash(error),
    );
}

/// senpi accepts an unknown; the Rust port takes the already-stringified crash text.
pub fn describe_crash(error: &str) -> String {
    error.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_hidden_stdout_write_is_a_noop() {
        append_hidden_tui_stdout("");
    }

    #[test]
    fn describe_crash_preserves_the_text() {
        assert_eq!(describe_crash("Error: boom"), "Error: boom");
    }

    #[test]
    fn an_entry_past_the_cap_rotates_the_log_to_one_generation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = dir.path().join("maho-debug.log");
        append_debug_log_entry_capped(&log, "first", "one", 50);
        append_debug_log_entry_capped(&log, "second", "two", 50);
        let current = std::fs::read_to_string(&log).expect("current log");
        assert!(current.contains("second") && !current.contains("first"));
        let rotated =
            std::fs::read_to_string(dir.path().join("maho-debug.log.1")).expect("rotated log");
        assert!(rotated.contains("first") && !rotated.contains("second"));
    }
}
