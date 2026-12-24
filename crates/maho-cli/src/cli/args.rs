//! Port of cli/args.ts. Unknown long flags remain available to native extensions.
use maho_ext_permission_system::cli::combine_permission_flag;
use std::collections::BTreeMap;

#[derive(Clone, PartialEq, Eq)]
pub enum FlagValue {
    Boolean(bool),
    String(String),
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    Text,
    Json,
    Rpc,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SessionRuntime {
    InProcess,
    Worker,
}
#[derive(Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub error: bool,
    pub message: String,
}
#[derive(Default, Clone)]
pub struct Args {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub api_key: Option<String>,
    pub system_prompt: Option<String>,
    pub append_system_prompt: Vec<String>,
    pub thinking: Option<String>,
    pub continue_session: bool,
    pub resume: bool,
    pub help: bool,
    pub version: bool,
    pub mode: Option<Mode>,
    pub name: Option<String>,
    pub no_session: bool,
    pub session: Option<String>,
    pub attach: Option<String>,
    pub session_id: Option<String>,
    /// Fresh-session ancestry (`--spawned-by <json>`).
    pub spawned_by: Option<maho_core::session_lifecycle_types::SpawnedBy>,
    pub fork: Option<String>,
    pub rebind: Option<String>,
    pub session_dir: Option<String>,
    pub models: Option<Vec<String>>,
    pub tools: Option<Vec<String>>,
    pub exclude_tools: Option<Vec<String>>,
    pub no_tools: bool,
    pub no_builtin_tools: bool,
    pub extensions: Vec<String>,
    pub no_extensions: bool,
    pub no_memory: bool,
    pub no_memory_lanes: bool,
    pub no_mcp: bool,
    pub print: bool,
    pub export: Option<String>,
    pub no_skills: bool,
    pub skills: Vec<String>,
    pub prompt_templates: Vec<String>,
    pub no_prompt_templates: bool,
    pub themes: Vec<String>,
    pub use_theme: Option<String>,
    pub no_themes: bool,
    pub no_context_files: bool,
    pub list_models: Option<String>,
    pub print_prompt_sizes: bool,
    pub list_tips: bool,
    pub offline: bool,
    pub tui_mode: Option<String>,
    pub verbose: bool,
    pub project_trust_override: Option<bool>,
    pub grok_neo: bool,
    pub multi_session: bool,
    /// Start the engine as a hand: loopless tool execution for a remote loop on `<agentDir>/rpc/hand.sock`.
    pub hand: bool,
    /// Start the headless engine: the machine-owned multi-session host on `<agentDir>/rpc/headless.sock`.
    pub headless: bool,
    /// `--mcp-presenter-fd 4`: the presenter bootstrap descriptor handed to the shared host.
    pub presenter_bootstrap_fd: Option<u32>,
    pub mcp_presenter_enforcement: bool,
    pub auto_title_sessions: bool,
    pub listen: Option<String>,
    pub session_runtime: Option<SessionRuntime>,
    /// Explicit tool runtime; `resolve_tool_runtime` owns the default and the env fallback.
    pub tool_runtime: Option<super::tool_runtime::ToolRuntimeKind>,
    pub read_stdin: bool,
    pub messages: Vec<String>,
    pub file_args: Vec<String>,
    pub unknown_flags: BTreeMap<String, FlagValue>,
    /// Why repeated permission flags cannot be combined; mhc then stops with exit code 2.
    pub permission_conflict: Option<String>,
    pub diagnostics: Vec<Diagnostic>,
}
/// On/off flags of the compiled-in extensions. The parser runs before any extension loads, so
/// without this list it cannot tell `--ulw-loop-disabled hello` (a switch, then the prompt) from
/// `--pi-rules-mode static` (a flag with a value) and would take the prompt as the value.
const BUILTIN_BOOLEAN_FLAGS: &[&str] = &[
    maho_task::TASK_FLAG,
    maho_task::usage_hint::USAGE_HINT_FLAG,
    maho_ultrawork::DISABLE_FLAG,
    maho_ultrawork::receipts::DISABLE_FLAG,
    maho_ultrawork::receipts::NUDGE_FLAG,
    maho_ultrawork::receipts::LEGACY_NUDGE_FLAG,
    maho_ulw_session::session::DISABLE_FLAG,
    maho_ulw_session::plan_continuation::DISABLE_FLAG,
    maho_skills::pointers::DISABLE_FLAG,
    maho_onboarding::tour::text::ONBOARD_FLAG,
    maho_side_panel::FLAG_NAME,
    maho_side_panel::FLAG_ALIAS,
    maho_ext_eni::ENI_FLAG,
    "no-ask-user",
    "no-model-fallback",
    "no-nested-agents",
    "no-recommended-models",
    "pi-rules-disabled",
    "ttsr-disabled",
];

/// Whether `name` (or the switch it negates, for `no-<name>`) is a known extension on/off flag.
pub fn is_known_boolean_flag(name: &str) -> bool {
    let known = |name: &str| {
        BUILTIN_BOOLEAN_FLAGS.contains(&name) || super::legacy_switches::is_legacy_flag(name)
    };
    known(name) || name.strip_prefix("no-").is_some_and(known)
}
pub fn normalize_session_name(value: &str) -> Option<&str> {
    let name = value.trim();
    (!name.is_empty()).then_some(name)
}
pub fn resolve_session_runtime(args: &Args) -> SessionRuntime {
    args.session_runtime.unwrap_or_else(|| {
        if args.headless && args.listen.is_none() {
            return SessionRuntime::InProcess;
        }
        if args.listen.as_deref().is_some_and(|s| s != "stdio://") {
            SessionRuntime::InProcess
        } else {
            SessionRuntime::Worker
        }
    })
}
/// senpi v2026.10.27-2 `createSessionManager`: ancestry applies to fresh sessions only, so a
/// `--spawned-by` next to a resume, continue, fork or rebind is ignored with this warning.
pub fn spawned_by_ignored_warning(args: &Args) -> Option<&'static str> {
    (args.spawned_by.is_some()
        && (args.session.is_some()
            || args.resume
            || args.continue_session
            || args.fork.is_some()
            || args.rebind.is_some()))
    .then_some("--spawned-by is ignored when resuming or forking a session.")
}

pub fn is_valid_thinking_level(value: &str) -> bool {
    matches!(
        value,
        "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
    )
}
impl Args {
    pub fn extension_switches(&self) -> super::default_extensions::ExtensionSwitches {
        super::default_extensions::ExtensionSwitches {
            no_extensions: self.no_extensions,
            no_memory: self.no_memory,
            no_memory_lanes: self.no_memory_lanes,
            no_mcp: self.no_mcp,
        }
    }
    fn diagnostic(&mut self, error: bool, message: impl Into<String>) {
        self.diagnostics.push(Diagnostic {
            error,
            message: message.into(),
        });
    }
    /// Keeps a flag for the extensions. The last value wins, as upstream, except for the permission
    /// flags, where a dropped value could be a deny rule.
    fn extension_flag(&mut self, name: &str, value: FlagValue) {
        let earlier = self.unknown_flags.get(name).filter(|_| {
            matches!(
                name,
                maho_ext_api::PERMISSION_RULES_FLAG | maho_ext_api::PERMISSION_PRESET_FLAG
            )
        });
        let value = match (earlier, value) {
            (Some(FlagValue::String(earlier)), FlagValue::String(later)) => {
                match combine_permission_flag(name, earlier, &later) {
                    Ok(combined) => FlagValue::String(combined),
                    Err(message) => {
                        self.permission_conflict = Some(message);
                        return;
                    }
                }
            }
            // The missing value stays an error.
            (Some(FlagValue::Boolean(_)), _) => return,
            (_, value) => value,
        };
        self.unknown_flags.insert(name.to_owned(), value);
    }
}
fn positional(result: &mut Args, value: &str) {
    if let Some(file) = value.strip_prefix('@') {
        result.file_args.push(file.to_owned());
    } else {
        result.messages.push(value.to_owned());
    }
}
fn string_option(arg: &str) -> bool {
    matches!(
        arg,
        "--provider"
            | "--model"
            | "--api-key"
            | "--system-prompt"
            | "--append-system-prompt"
            | "--session"
            | "--session-id"
            | "--fork"
            | "--rebind"
            | "--session-dir"
            | "--models"
            | "--tools"
            | "-t"
            | maho_ext_api::EXCLUDE_TOOLS_OPTION
            | "-xt"
            | "--thinking"
            | "--export"
            | "--extension"
            | "-e"
            | "--skill"
            | "--prompt-template"
            | "--theme"
    )
}
fn requires_value(arg: &str) -> bool {
    string_option(arg)
        || matches!(
            arg,
            "--mode"
                | "--name"
                | "-n"
                | "--listen"
                | "--use-theme"
                | "--session-runtime"
                | "--tool-runtime"
                | "--tui-mode"
                | "--mcp-presenter-fd"
                | "--spawned-by"
        )
}
fn recognized_option(arg: &str, grok_neo_enabled: bool) -> bool {
    requires_value(arg)
        || (arg == "--grok-neo" && grok_neo_enabled)
        || arg.starts_with("--attach=")
        || matches!(
            arg,
            "--" | "--help"
                | "-h"
                | "--version"
                | "-v"
                | "--continue"
                | "-c"
                | "--resume"
                | "-r"
                | "--no-session"
                | "--no-tools"
                | "-nt"
                | "--no-builtin-tools"
                | "-nbt"
                | "--no-extensions"
                | "-ne"
                | "--no-memory"
                | "--no-memory-lanes"
                | "--no-mcp"
                | "--no-skills"
                | "-ns"
                | "--no-prompt-templates"
                | "-np"
                | "--no-themes"
                | "--no-context-files"
                | "-nc"
                | "--verbose"
                | "--approve"
                | "-a"
                | "--no-approve"
                | "-na"
                | "--offline"
                | "--multi-session"
                | "--hand"
                | "--headless"
                | "--mcp-presenter-enforcement"
                | "--auto-title-sessions"
                | "--print-prompt-sizes"
                | "--list-tips"
                | "--print"
                | "-p"
                | "--list-models"
                | "--attach"
        )
}
pub fn parse_args(args: &[String], grok_neo_enabled: bool) -> Result<Args, String> {
    let mut result = Args::default();
    if args.first().is_some_and(|arg| arg == "app-server") {
        result.diagnostic(true, format!("The app-server command has been removed. Use \"{} --mode rpc\" for process integration.", maho_core::config::app_name()));
        return Ok(result);
    }
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        let next = args.get(i + 1).map(String::as_str);
        if requires_value(arg) && next.is_none_or(|v| recognized_option(v, grok_neo_enabled)) {
            result.diagnostic(true, format!("{arg} requires a value"));
            i += 1;
            continue;
        }
        match arg {
            "--" => {
                for value in &args[i + 1..] {
                    positional(&mut result, value);
                }
                break;
            }
            "--help" | "-h" => result.help = true,
            "--version" | "-v" => result.version = true,
            "--continue" | "-c" => result.continue_session = true,
            "--resume" | "-r" => result.resume = true,
            "--no-session" => result.no_session = true,
            "--no-tools" | "-nt" => result.no_tools = true,
            "--no-builtin-tools" | "-nbt" => result.no_builtin_tools = true,
            "--no-extensions" | "-ne" => result.no_extensions = true,
            "--no-memory" => result.no_memory = true,
            "--no-memory-lanes" => result.no_memory_lanes = true,
            "--no-mcp" => result.no_mcp = true,
            "--no-skills" | "-ns" => result.no_skills = true,
            "--no-prompt-templates" | "-np" => result.no_prompt_templates = true,
            "--no-themes" => result.no_themes = true,
            "--no-context-files" | "-nc" => result.no_context_files = true,
            "--verbose" => result.verbose = true,
            "--approve" | "-a" => result.project_trust_override = Some(true),
            "--no-approve" | "-na" => result.project_trust_override = Some(false),
            "--offline" => result.offline = true,
            "--grok-neo" if grok_neo_enabled => result.grok_neo = true,
            "--multi-session" => result.multi_session = true,
            "--hand" => result.hand = true,
            "--headless" => result.headless = true,
            "--mcp-presenter-fd" => {
                if next == Some("4") {
                    result.presenter_bootstrap_fd = Some(4);
                } else {
                    result.diagnostic(true, "Invalid presenter bootstrap descriptor");
                }
                i += 1;
            }
            "--mcp-presenter-enforcement" => result.mcp_presenter_enforcement = true,
            "--spawned-by" => match next {
                Some(value) if !value.starts_with('-') => {
                    i += 1;
                    match serde_json::from_str::<serde_json::Value>(value) {
                        Ok(ancestry) => match maho_core::session_spawned_by::read_spawned_by(&ancestry) {
                            Some(spawned_by) => result.spawned_by = Some(spawned_by),
                            None => result.diagnostic(
                                true,
                                "--spawned-by requires non-empty parentSessionId, rootSessionId, and taskId strings",
                            ),
                        },
                        Err(_) => result.diagnostic(true, "--spawned-by must be valid JSON"),
                    }
                }
                _ => result.diagnostic(true, "--spawned-by requires a JSON object"),
            },
            "--auto-title-sessions" => result.auto_title_sessions = true,
            "--print-prompt-sizes" => result.print_prompt_sizes = true,
            "--list-tips" => result.list_tips = true,
            "--print" | "-p" => {
                result.print = true;
                if let Some(value) = next.filter(|v| {
                    !v.starts_with('@') && (!v.starts_with('-') || v.starts_with("---"))
                }) {
                    result.messages.push(value.to_owned());
                    i += 1;
                }
            }
            "--name" | "-n" => {
                if let Some(value) = next {
                    result.name = Some(value.to_owned());
                    i += 1;
                } else {
                    result.diagnostic(true, "--name requires a value");
                }
            }
            "--use-theme" => {
                if let Some(value) = next.filter(|v| !v.starts_with('-')) {
                    result.use_theme = Some(value.to_owned());
                    i += 1;
                } else {
                    result.diagnostic(true, "--use-theme requires a theme name");
                }
            }
            "--tui-mode" => match next {
                Some("regular" | "fullscreen") => {
                    result.tui_mode = next.map(str::to_owned);
                    i += 1;
                }
                Some(value) if !value.starts_with('-') => {
                    result.diagnostic(
                        true,
                        format!("Invalid TUI mode \"{value}\". Valid values: regular, fullscreen"),
                    );
                    i += 1;
                }
                _ => result.diagnostic(true, "--tui-mode requires regular or fullscreen"),
            },
            "--session-runtime" => {
                if next.is_some_and(|v| !v.starts_with("--")) {
                    i += 1;
                }
                match next {
                    Some("in-process") => result.session_runtime = Some(SessionRuntime::InProcess),
                    Some("worker") => result.session_runtime = Some(SessionRuntime::Worker),
                    _ => result.diagnostic(true, "--session-runtime must be in-process or worker"),
                }
            }
            "--tool-runtime" => {
                if next.is_some_and(|v| !v.starts_with("--")) {
                    i += 1;
                }
                match next.and_then(super::tool_runtime::ToolRuntimeKind::parse) {
                    Some(kind) => result.tool_runtime = Some(kind),
                    None => result.diagnostic(true, "--tool-runtime must be in-process or child"),
                }
            }
            "--listen" => {
                if let Some(value) = next.filter(|v| !v.starts_with("--")) {
                    result.listen = Some(value.to_owned());
                    result.multi_session = true;
                    i += 1;
                } else {
                    result.diagnostic(true, "--listen requires a value");
                }
            }
            "--list-models" => {
                let search = next.filter(|v| !v.starts_with('-') && !v.starts_with('@'));
                result.list_models = Some(search.unwrap_or("").to_owned());
                if search.is_some() {
                    i += 1;
                }
            }
            _ if string_option(arg) => {
                if let Some(value) = next {
                    i += 1;
                    match arg {
                        "--provider" => {
                            if let Some(error) =
                                maho_ai::legacy_provider_ids::legacy_provider_id_rejection(value)
                            {
                                return Err(error);
                            }
                            result.provider = Some(value.to_owned());
                        }
                        "--model" => result.model = Some(value.to_owned()),
                        "--api-key" => result.api_key = Some(value.to_owned()),
                        "--system-prompt" => result.system_prompt = Some(value.to_owned()),
                        "--append-system-prompt" => {
                            result.append_system_prompt.push(value.to_owned())
                        }
                        "--session" => result.session = Some(value.to_owned()),
                        "--session-id" => result.session_id = Some(value.to_owned()),
                        "--fork" => result.fork = Some(value.to_owned()),
                        "--rebind" => result.rebind = Some(value.to_owned()),
                        "--session-dir" => result.session_dir = Some(value.to_owned()),
                        "--models" => {
                            result.models =
                                Some(value.split(',').map(|v| v.trim().to_owned()).collect())
                        }
                        "--tools" | "-t" => {
                            result.tools = Some(
                                value
                                    .split(',')
                                    .map(str::trim)
                                    .filter(|v| !v.is_empty())
                                    .map(str::to_owned)
                                    .collect(),
                            )
                        }
                        maho_ext_api::EXCLUDE_TOOLS_OPTION | "-xt" => {
                            result.exclude_tools = Some(
                                value
                                    .split(',')
                                    .map(str::trim)
                                    .filter(|v| !v.is_empty())
                                    .map(str::to_owned)
                                    .collect(),
                            )
                        }
                        "--thinking" => {
                            if is_valid_thinking_level(value) {
                                result.thinking = Some(value.to_owned());
                            } else {
                                result.diagnostic(false, format!("Invalid thinking level \"{value}\". Valid values: off, minimal, low, medium, high, xhigh, max"));
                            }
                        }
                        "--export" => result.export = Some(value.to_owned()),
                        "--extension" | "-e" => result.extensions.push(value.to_owned()),
                        "--skill" => result.skills.push(value.to_owned()),
                        "--prompt-template" => result.prompt_templates.push(value.to_owned()),
                        "--theme" => result.themes.push(value.to_owned()),
                        _ => unreachable!(),
                    }
                }
            }
            "--mode" => match next {
                None => result.diagnostic(true, "--mode requires text, json, or rpc"),
                Some(value) if value.starts_with('-') => {
                    result.diagnostic(true, "--mode requires text, json, or rpc")
                }
                Some("text") => {
                    result.mode = Some(Mode::Text);
                    i += 1;
                }
                Some("json") => {
                    result.mode = Some(Mode::Json);
                    i += 1;
                }
                Some("rpc") => {
                    result.mode = Some(Mode::Rpc);
                    i += 1;
                }
                Some(value) => {
                    i += 1;
                    result.diagnostic(
                        true,
                        format!("Invalid mode \"{value}\". Valid values: text, json, rpc"),
                    );
                }
            },
            _ if arg.starts_with('@') => positional(&mut result, arg),
            _ if arg.starts_with("--") => {
                let name = &arg[2..];
                if let Some((name, value)) = name.split_once('=') {
                    result.extension_flag(name, FlagValue::String(value.to_owned()));
                } else if is_known_boolean_flag(name) {
                    result.extension_flag(name, FlagValue::Boolean(true));
                } else if let Some(value) =
                    next.filter(|v| !v.starts_with('-') && !v.starts_with('@'))
                {
                    result.extension_flag(name, FlagValue::String(value.to_owned()));
                    i += 1;
                } else {
                    result.extension_flag(name, FlagValue::Boolean(true));
                }
            }
            "-" => result.read_stdin = true,
            _ if arg.starts_with('-') => result.diagnostic(true, format!("Unknown option: {arg}")),
            _ => positional(&mut result, arg),
        }
        i += 1;
    }
    if result.listen.is_some() && result.mode != Some(Mode::Rpc) && !result.hand && !result.headless
    {
        result.diagnostic(true, "--listen requires --mode rpc or --headless");
    }
    super::attach_args::apply_attach_args(&mut result);
    super::engine_mode_args::apply_engine_mode_args(&mut result);
    Ok(result)
}
pub fn help_text(grok_neo_enabled: bool, extension_flags: &str) -> String {
    include_str!("help.txt")
        .replace(
            "{grok_neo}",
            if grok_neo_enabled {
                "  --grok-neo                     Launch the experimental grok interactive chrome\n"
            } else {
                ""
            },
        )
        .replace("{extension_flags}", extension_flags)
}
pub fn extension_flags_text(flags: &[serde_json::Value]) -> String {
    if flags.is_empty() {
        return String::new();
    }
    let lines = flags
        .iter()
        .map(|flag| {
            let name = flag["name"].as_str().unwrap_or_default();
            let value = if flag["type"] == "string" {
                " <value>"
            } else {
                ""
            };
            let description = flag["description"].as_str().map_or_else(
                || {
                    format!(
                        "Registered by {}",
                        flag["extensionPath"].as_str().unwrap_or_default()
                    )
                },
                str::to_owned,
            );
            // At least two spaces between flag and description, even for a flag longer than
            // the column.
            let flag = format!("  --{name}{value}");
            format!("{flag:<28}  {description}")
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!("\n{lines}\n")
}
