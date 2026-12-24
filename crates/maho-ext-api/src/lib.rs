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
/// Process-environment writes made by extensions. They live beside the readers they must win over.
pub use maho_support::process_env;
pub mod provider_login_start;
pub mod settle_observer;
pub use settle_observer::*;
pub mod types;
pub use maho_tools::secret_output_redactor::{RedactedStream, SecretOutputRedactor};
pub use maho_tui::utils::wrap_text_with_ansi as notice_wrap_text;
pub use offload::*;
pub use types::*;

/// The permission system's flags: `maho-ext-permission-system` registers them, the CLI reads the
/// preset and a delegated child inherits both.
pub const PERMISSION_RULES_FLAG: &str = "permission";
pub const PERMISSION_PRESET_FLAG: &str = "permission-preset";
/// The CLI option that keeps tools out of a session (`--exclude-tools a,b`); children inherit it.
pub const EXCLUDE_TOOLS_OPTION: &str = "--exclude-tools";
/// Runtime flag of a session started without the memory engine (`--no-memory`).
pub const NO_MEMORY_FLAG: &str = "no-memory";
/// Runtime flag of a session whose transcript no memory lane may read (`--no-memory-lanes`): it is
/// not saved, or a session that is not saved started it.
pub const NO_MEMORY_LANES_FLAG: &str = "no-memory-lanes";
/// Runtime flag of a session started without MCP servers (`--no-mcp`).
pub const NO_MCP_FLAG: &str = "no-mcp";

/// The permission mode a session hands on to every session it starts (a delegated task, a memory
/// lane worker, a thread, the delivery of a scheduled job): its `--permission-preset` and
/// `--permission` values (`None` = not set there), its `--exclude-tools` entries, and whether it runs
/// without memory (`--no-memory`) or MCP servers (`--no-mcp`). A started
/// session never runs with less restriction than the session that started it; with no UI to ask,
/// a print-mode child's "ask" answers are denials.
///
/// The serde names are the fields of a scheduled job record, which keeps its creator's mode. Each
/// is optional there, so a record written before the mode was kept reads as no mode.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ChildPermissions {
    #[serde(
        rename = "permissionPreset",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub preset: Option<String>,
    #[serde(
        rename = "permission",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub rules: Option<String>,
    #[serde(
        rename = "excludeTools",
        default,
        skip_serializing_if = "Vec::is_empty"
    )]
    pub exclude_tools: Vec<String>,
    #[serde(
        rename = "noMemory",
        default,
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub no_memory: bool,
    #[serde(
        rename = "noMemoryLanes",
        default,
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub no_memory_lanes: bool,
    #[serde(rename = "noMcp", default, skip_serializing_if = "std::ops::Not::not")]
    pub no_mcp: bool,
}

impl ChildPermissions {
    /// The mode of the session `runtime` belongs to, read live. Fails once the runtime is retired;
    /// each caller decides whether the last values it read stand in.
    pub fn read(runtime: &ExtensionRuntime) -> Result<Self, ExtensionFailure> {
        // The exclusions fail on a retired runtime; the flag snapshot never panics on one.
        let exclude_tools = runtime.excluded_tool_names()?;
        let flags = runtime.flag_values();
        let text = |name: &str| match flags.get(name) {
            Some(FlagValue::String(value)) if !value.trim().is_empty() => Some(value.clone()),
            _ => None,
        };
        Ok(Self {
            preset: text(PERMISSION_PRESET_FLAG),
            rules: text(PERMISSION_RULES_FLAG),
            exclude_tools,
            no_memory: flags.get(NO_MEMORY_FLAG) == Some(&FlagValue::Boolean(true)),
            no_memory_lanes: flags.get(NO_MEMORY_LANES_FLAG) == Some(&FlagValue::Boolean(true)),
            no_mcp: flags.get(NO_MCP_FLAG) == Some(&FlagValue::Boolean(true)),
        })
    }

    /// The mhc arguments that apply this mode: `--exclude-tools`, `--permission-preset`,
    /// `--permission`, `--no-memory`, `--no-memory-lanes`, then `--no-mcp`; none for a value that is not set.
    pub fn args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if !self.exclude_tools.is_empty() {
            args.push(EXCLUDE_TOOLS_OPTION.to_owned());
            args.push(self.exclude_tools.join(","));
        }
        if let Some(preset) = &self.preset {
            args.push(format!("--{PERMISSION_PRESET_FLAG}"));
            args.push(preset.clone());
        }
        if let Some(rules) = &self.rules {
            args.push(format!("--{PERMISSION_RULES_FLAG}"));
            args.push(rules.clone());
        }
        for (flag, set) in [
            (NO_MEMORY_FLAG, self.no_memory),
            (NO_MEMORY_LANES_FLAG, self.no_memory_lanes),
            (NO_MCP_FLAG, self.no_mcp),
        ] {
            if set {
                args.push(format!("--{flag}"));
            }
        }
        args
    }

    /// Whether no mode is set: every value is at its default.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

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
