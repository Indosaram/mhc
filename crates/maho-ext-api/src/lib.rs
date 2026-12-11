//! Native, statically registered extension contracts. No host or interactive dependency.
pub mod background_jobs;
pub use background_jobs::{
    BackgroundJob, BackgroundJobs, register_background_jobs, running_background_jobs,
    stop_background_jobs,
};
pub mod goal_lifecycle;
/// Per-call input identity the host scopes over a call's hooks and body (permission dispatch).
pub use maho_agent::invocation_input;
pub mod lifecycle_api;
pub use lifecycle_api::*;
pub mod mcp_server_registry;
pub mod mcp_wire;
pub mod offload;
pub mod private_dir;
pub mod process_env;
pub mod provider_login_start;
pub mod settle_observer;
pub use settle_observer::*;
pub mod types;
pub use maho_tools::secret_output_redactor::{RedactedStream, SecretOutputRedactor};
pub use maho_tui::utils::wrap_text_with_ansi as notice_wrap_text;
pub use offload::*;
pub use types::*;

/// Write one diagnostic line to the process stderr sink. While the interactive TUI owns the
/// terminal this lands in the hidden debug log instead of corrupting the rendered frame.
pub fn diagnostic(message: &str) {
    maho_tui::process_stdio::stderr_write(&format!("{message}\n"));
}
pub fn notice_background(text: &str, width: usize, background: &str) -> String {
    let padding = width.saturating_sub(maho_tui::utils::visible_width(text));
    let padded = format!("{text}{}", " ".repeat(padding));
    maho_tui::utils::apply_background_to_line(&padded, width, &|line| {
        format!("{background}{line}\x1b[49m")
    })
}
