//! LSP tools, `/lsp` command and post-edit diagnostics on the maho extension API.
use crate::config::{ConfigPaths, ignored_project_commands, merged_servers};
use crate::hooks::{HookChain, Mutation};
use crate::manager::{DaemonMode, LspManager, LspManagerOptions};
use crate::post_edit::{LspDiagnosticsHook, MUTATION_TOOLS, extract_mutated_file_paths};
use crate::servers::{BUILTIN_SERVERS, INSTALL_RECIPES};
use crate::tools::{LspTools, ToolOutput};
use maho_ext_api::{
    EventKind, EventResult, Extension, ExtensionApi, ExtensionEvent, FlagType, FlagValue,
    NotificationType, ToolCall, ToolContent, ToolDefinition, ToolError, ToolExecutionMode,
    ToolExposure, ToolHookStatusUpdater, ToolResult, ToolResultEventResult,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const STATUS_KEY: &str = "lsp";

/// Extension flag: `false` turns the whole LSP extension off (tools, hook, status, `/lsp`).
pub const TOOLS_ENABLED_FLAG: &str = "omo-senpi-lsp-tools-enabled";
/// Extension flag: `false` keeps the tools but skips diagnostics after file mutations.
pub const POST_EDIT_DIAGNOSTICS_FLAG: &str = "omo-senpi-lsp-post-edit-diagnostics-enabled";
/// Tool-search group the six LSP tools are listed under.
pub const SEARCH_GROUP: &str = "lsp";
/// Tool-hook status shown while post-edit diagnostics run.
pub const POST_EDIT_STATUS: &str = "Checking LSP diagnostics";

/// A switch flag's value: off for boolean `false` or the strings `false`/`0`/`off`/`no` (any
/// case); on otherwise, including when unset. The CLI hands `--name=value` over as a string.
pub fn flag_enabled(value: Option<FlagValue>) -> bool {
    match value {
        Some(FlagValue::Boolean(enabled)) => enabled,
        Some(FlagValue::String(text)) => !matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "false" | "0" | "off" | "no"
        ),
        None => true,
    }
}

/// Shows the hook status, then runs the post-edit chain and returns the texts to append.
pub async fn run_post_edit_chain(
    chain: &HookChain,
    mutation: &Mutation,
    status: Option<&ToolHookStatusUpdater>,
) -> Vec<String> {
    if let Some(update) = status {
        update(POST_EDIT_STATUS);
    }
    chain.run(mutation).await
}

static SHARED: Mutex<Option<Arc<LspManager>>> = Mutex::new(None);

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Process-wide manager shared by every session's LSP extension (created on first use).
pub fn shared_manager(options: &LspManagerOptions) -> Arc<LspManager> {
    let mut shared = lock(&SHARED);
    if let Some(manager) = shared.as_ref() {
        return Arc::clone(manager);
    }
    let manager = LspManager::new(options.clone());
    *shared = Some(Arc::clone(&manager));
    manager
}

/// Stops and forgets the shared manager (session shutdown); the next use starts a fresh one.
pub async fn dispose_shared_manager() {
    let manager = lock(&SHARED).take();
    if let Some(manager) = manager {
        manager.stop_all().await;
    }
}

/// The LSP extension.
#[derive(Clone, Debug, Default)]
pub struct LspExtension {
    /// User config directory holding `lsp-client.json` (mhc's agent dir).
    pub agent_dir: Option<PathBuf>,
    pub home: Option<PathBuf>,
    pub daemon: DaemonMode,
    /// Run `lsp_diagnostics` after `write`/`edit`/`apply_patch` and append errors.
    pub post_edit_diagnostics: bool,
}

impl LspExtension {
    /// Settings from the environment: daemon links when the `mhc-lsp` sibling exists and
    /// `MHC_LSP_DAEMON` does not disable them.
    pub fn from_env(agent_dir: Option<PathBuf>) -> Self {
        let home =
            std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
        Self {
            agent_dir,
            home,
            daemon: default_daemon_mode(),
            post_edit_diagnostics: true,
        }
    }
}

#[cfg(unix)]
fn default_daemon_mode() -> DaemonMode {
    match crate::daemon::daemon_binary() {
        Some(binary) => DaemonMode::Auto {
            binary,
            socket: crate::daemon::default_socket_path(),
        },
        None => DaemonMode::Off,
    }
}

#[cfg(not(unix))]
fn default_daemon_mode() -> DaemonMode {
    DaemonMode::Off
}

fn result(output: ToolOutput) -> ToolResult {
    ToolResult {
        content: vec![ToolContent::text(output.text)],
        details: Some(output.details),
        structured_content: None,
        is_error: None,
    }
}

fn string_param(params: &Value, key: &str) -> Result<String, ToolError> {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| ToolError::Message(format!("Missing required parameter: {key}")))
}

fn number_param(params: &Value, key: &str) -> Result<u32, ToolError> {
    params
        .get(key)
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value >= 0.0)
        .map(|value| value as u32)
        .ok_or_else(|| ToolError::Message(format!("Missing required parameter: {key}")))
}

type Operation = Arc<
    dyn Fn(
            LspTools,
            PathBuf,
            Value,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<ToolOutput, ToolError>> + Send>,
        > + Send
        + Sync,
>;

fn define(
    tools: &LspTools,
    fallback_cwd: &Path,
    name: &str,
    label: &str,
    description: &str,
    parameters: Value,
    operation: Operation,
) -> ToolDefinition {
    let tools = tools.clone();
    let fallback_cwd = fallback_cwd.to_path_buf();
    let mut definition = ToolDefinition::new(
        name,
        description,
        parameters,
        Arc::new(move |call: ToolCall<'_>| {
            let tools = tools.clone();
            let cwd = call.context.map_or_else(
                || fallback_cwd.clone(),
                |context| context.cwd().to_path_buf(),
            );
            let params = call.params.clone();
            let operation = Arc::clone(&operation);
            let signal = call.signal.clone();
            Box::pin(async move {
                tokio::select! {
                    output = operation(tools, cwd, params) => output.map(result),
                    () = signal.cancelled() => Err(ToolError::Aborted),
                }
            })
        }),
    );
    definition.label = label.to_owned();
    definition.exposure = Some(ToolExposure::Search);
    definition.search_group = Some(SEARCH_GROUP.to_owned());
    definition.allow_lazy_activation = Some(true);
    definition.search_keywords = Some(
        search_keywords(name)
            .iter()
            .map(|keyword| (*keyword).to_owned())
            .collect(),
    );
    definition
}

/// Words a user would reach for when asking for each LSP operation.
fn search_keywords(name: &str) -> &'static [&'static str] {
    match name {
        "lsp_diagnostics" => &[
            "lsp",
            "diagnostics",
            "errors",
            "warnings",
            "type check",
            "compile errors",
            "lint",
        ],
        "lsp_goto_definition" => &[
            "lsp",
            "definition",
            "goto",
            "go to definition",
            "jump",
            "declaration",
            "where defined",
        ],
        "lsp_find_references" => &[
            "lsp",
            "references",
            "usages",
            "callers",
            "find uses",
            "who calls",
        ],
        "lsp_symbols" => &[
            "lsp",
            "symbols",
            "outline",
            "document symbols",
            "workspace symbols",
            "functions",
            "classes",
        ],
        "lsp_prepare_rename" => &["lsp", "rename", "prepare rename", "can rename", "refactor"],
        "lsp_rename" => &["lsp", "rename", "rename symbol", "refactor", "identifier"],
        _ => &["lsp"],
    }
}

fn lsp_error(error: crate::error::LspError) -> ToolError {
    ToolError::Message(error.to_string())
}

fn position_schema(extra: Value, required: &[&str]) -> Value {
    let mut properties = json!({
        "filePath": {"type": "string", "description": "Path to the source file"},
        "line": {"type": "number", "description": "1-based line of the symbol"},
        "character": {"type": "number", "description": "0-based column of the symbol on that line"}
    });
    if let (Some(target), Some(extra)) = (properties.as_object_mut(), extra.as_object()) {
        target.extend(extra.clone());
    }
    json!({"type": "object", "properties": properties, "required": required})
}

/// The six tool definitions over `tools`.
pub fn tool_definitions(tools: &LspTools, cwd: &Path) -> Vec<ToolDefinition> {
    let diagnostics = define(
        tools,
        cwd,
        "lsp_diagnostics",
        "LSP Diagnostics",
        "Get errors, warnings, and hints from the language server BEFORE running build. Works for both single files and directories - file extension is auto-detected for directories.",
        json!({"type": "object", "properties": {
            "filePath": {"type": "string", "description": "File or directory path to check diagnostics for"},
            "severity": {"type": "string", "enum": ["error", "warning", "information", "hint", "all"], "description": "Filter by severity level"}
        }, "required": ["filePath"]}),
        Arc::new(|tools, cwd, params| {
            Box::pin(async move {
                let file = string_param(&params, "filePath")?;
                tools
                    .diagnostics(&cwd, &file, params.get("severity").and_then(Value::as_str))
                    .await
                    .map_err(lsp_error)
            })
        }),
    );
    let definition = define(
        tools,
        cwd,
        "lsp_goto_definition",
        "LSP Goto Definition",
        "Jump to symbol definition. Find WHERE something is defined.",
        position_schema(json!({}), &["filePath", "line", "character"]),
        Arc::new(|tools, cwd, params| {
            Box::pin(async move {
                let file = string_param(&params, "filePath")?;
                tools
                    .goto_definition(
                        &cwd,
                        &file,
                        number_param(&params, "line")?,
                        number_param(&params, "character")?,
                    )
                    .await
                    .map_err(lsp_error)
            })
        }),
    );
    let references = define(
        tools,
        cwd,
        "lsp_find_references",
        "LSP Find References",
        "Find ALL usages/references of a symbol across the entire workspace.",
        position_schema(
            json!({"includeDeclaration": {"type": "boolean", "description": "Include the declaration itself (default: true)"}}),
            &["filePath", "line", "character"],
        ),
        Arc::new(|tools, cwd, params| {
            Box::pin(async move {
                let file = string_param(&params, "filePath")?;
                let include = params
                    .get("includeDeclaration")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                tools
                    .find_references(
                        &cwd,
                        &file,
                        number_param(&params, "line")?,
                        number_param(&params, "character")?,
                        include,
                    )
                    .await
                    .map_err(lsp_error)
            })
        }),
    );
    let symbols = define(
        tools,
        cwd,
        "lsp_symbols",
        "LSP Symbols",
        "Get symbols from a file (document) or search across the workspace. Use scope='document' for a file outline, scope='workspace' for project-wide symbol search.",
        json!({"type": "object", "properties": {
            "filePath": {"type": "string", "description": "File path used as LSP context"},
            "scope": {"type": "string", "enum": ["document", "workspace"], "description": "'document' for file symbols, 'workspace' for project-wide search"},
            "query": {"type": "string", "description": "Symbol name to search (required for workspace scope)"},
            "limit": {"type": "number", "description": "Max results (default: 200)"}
        }, "required": ["filePath", "scope"]}),
        Arc::new(|tools, cwd, params| {
            Box::pin(async move {
                let file = string_param(&params, "filePath")?;
                let scope = string_param(&params, "scope")?;
                let limit = params
                    .get("limit")
                    .and_then(Value::as_f64)
                    .filter(|limit| *limit >= 0.0)
                    .map(|limit| limit as usize);
                tools
                    .symbols(
                        &cwd,
                        &file,
                        &scope,
                        params.get("query").and_then(Value::as_str),
                        limit,
                    )
                    .await
                    .map_err(lsp_error)
            })
        }),
    );
    let prepare = define(
        tools,
        cwd,
        "lsp_prepare_rename",
        "LSP Prepare Rename",
        "Check if rename is valid at a given position. Use BEFORE lsp_rename.",
        position_schema(json!({}), &["filePath", "line", "character"]),
        Arc::new(|tools, cwd, params| {
            Box::pin(async move {
                let file = string_param(&params, "filePath")?;
                tools
                    .prepare_rename(
                        &cwd,
                        &file,
                        number_param(&params, "line")?,
                        number_param(&params, "character")?,
                    )
                    .await
                    .map_err(lsp_error)
            })
        }),
    );
    let mut rename = define(
        tools,
        cwd,
        "lsp_rename",
        "LSP Rename",
        "Rename symbol across the entire workspace. APPLIES changes to all files.",
        position_schema(
            json!({"newName": {"type": "string", "description": "New symbol name"}}),
            &["filePath", "line", "character", "newName"],
        ),
        Arc::new(|tools, cwd, params| {
            Box::pin(async move {
                let file = string_param(&params, "filePath")?;
                let new_name = string_param(&params, "newName")?;
                tools
                    .rename(
                        &cwd,
                        &file,
                        number_param(&params, "line")?,
                        number_param(&params, "character")?,
                        &new_name,
                    )
                    .await
                    .map_err(lsp_error)
            })
        }),
    );
    rename.execution_mode = Some(ToolExecutionMode::Sequential);
    vec![
        diagnostics,
        definition,
        references,
        symbols,
        prepare,
        rename,
    ]
}

fn status_text(manager: &LspManager) -> Option<String> {
    let rows = manager.snapshot();
    if rows.is_empty() {
        return None;
    }
    let alive = rows
        .iter()
        .filter(|row| row.alive && !row.initializing)
        .count();
    let initializing = rows.iter().filter(|row| row.initializing).count();
    let mut parts = Vec::new();
    if alive > 0 {
        parts.push(format!("LSP {alive}"));
    }
    if initializing > 0 {
        parts.push(format!("init {initializing}"));
    }
    Some(parts.join(" "))
}

impl Extension for LspExtension {
    fn register(&self, api: &mut ExtensionApi) {
        api.register_flag(
            TOOLS_ENABLED_FLAG,
            FlagType::String {
                default: Some("true".to_owned()),
            },
            Some("Enable the LSP tools, /lsp and post-edit diagnostics (true|false)".to_owned()),
        );
        api.register_flag(
            POST_EDIT_DIAGNOSTICS_FLAG,
            FlagType::String {
                default: Some("true".to_owned()),
            },
            Some("Append LSP diagnostics after write/edit/apply_patch (true|false)".to_owned()),
        );
        if !flag_enabled(api.get_flag(TOOLS_ENABLED_FLAG)) {
            return;
        }
        let options = LspManagerOptions {
            daemon: self.daemon.clone(),
            ..LspManagerOptions::default()
        };
        let config =
            ConfigPaths::standard(&api.cwd, self.agent_dir.as_deref(), self.home.as_deref());
        for (path, ids) in ignored_project_commands(&config) {
            maho_ext_api::diagnostic(&format!(
                "lsp: ignored `command`/`env` of {} in project config {}; a server binary can only be set in the user config (~/.omo/agent/lsp-client.json)",
                ids.join(", "),
                path.display()
            ));
        }
        let tools = LspTools::new(shared_manager(&options), config.clone());
        for definition in tool_definitions(&tools, &api.cwd) {
            if let Err(error) = api.try_register_tool(definition) {
                maho_ext_api::diagnostic(&format!("lsp: {error}"));
            }
        }
        // Flag values given on the command line are applied after registration, so a session that
        // starts with the tools switched off drops them from the active set here.
        let tool_names: Vec<String> = tool_definitions(&tools, &api.cwd)
            .into_iter()
            .map(|definition| definition.name)
            .collect();
        let status = |options: LspManagerOptions,
                      runtime: maho_ext_api::ExtensionRuntime,
                      drop_tools: Option<Vec<String>>|
         -> maho_ext_api::ExtensionHandler {
            Arc::new(move |_event, ctx| {
                let manager = shared_manager(&options);
                let runtime = runtime.clone();
                let drop_tools = drop_tools.clone();
                Box::pin(async move {
                    if !flag_enabled(runtime.get_flag(TOOLS_ENABLED_FLAG)) {
                        if let Some(names) = drop_tools
                            && let Ok(actions) = runtime.session_actions()
                            && let Ok(active) = actions.get_active_tools()
                        {
                            let kept = active
                                .into_iter()
                                .filter(|name| !names.contains(name))
                                .collect();
                            if let Err(error) = actions.set_active_tools(kept) {
                                maho_ext_api::diagnostic(&format!("lsp: {}", error.message));
                            }
                        }
                        return Ok(EventResult::None);
                    }
                    ctx.ui
                        .set_status(STATUS_KEY, status_text(&manager).as_deref());
                    Ok(EventResult::None)
                })
            })
        };
        api.on(
            EventKind::SessionStart,
            status(options.clone(), api.runtime.clone(), Some(tool_names)),
        );
        api.on(
            EventKind::TurnEnd,
            status(options.clone(), api.runtime.clone(), None),
        );
        if self.post_edit_diagnostics && flag_enabled(api.get_flag(POST_EDIT_DIAGNOSTICS_FLAG)) {
            let hook_tools = tools.clone();
            let runtime = api.runtime.clone();
            api.on(
                EventKind::ToolResult,
                Arc::new(move |event, ctx| {
                    let chain = HookChain::default().with_hook(Arc::new(LspDiagnosticsHook {
                        tools: hook_tools.clone(),
                    }));
                    let enabled = flag_enabled(runtime.get_flag(TOOLS_ENABLED_FLAG))
                        && flag_enabled(runtime.get_flag(POST_EDIT_DIAGNOSTICS_FLAG));
                    Box::pin(async move {
                        let ExtensionEvent::ToolResult(event) = event else {
                            return Ok(EventResult::None);
                        };
                        if !enabled
                            || event.is_error
                            || !MUTATION_TOOLS.contains(&event.tool_name.as_str())
                        {
                            return Ok(EventResult::None);
                        }
                        let files = extract_mutated_file_paths(&event.input);
                        if files.is_empty() {
                            return Ok(EventResult::None);
                        }
                        let mutation = Mutation {
                            tool_name: event.tool_name.clone(),
                            tool_call_id: event.tool_call_id.clone(),
                            cwd: ctx.cwd.clone(),
                            files,
                        };
                        let texts = run_post_edit_chain(
                            &chain,
                            &mutation,
                            ctx.update_tool_hook_status.as_ref(),
                        )
                        .await;
                        if texts.is_empty() {
                            return Ok(EventResult::None);
                        }
                        let mut content = event.content.clone();
                        content.extend(texts.into_iter().map(ToolContent::text));
                        Ok(EventResult::ToolResult(ToolResultEventResult {
                            content: Some(content),
                            details: None,
                            is_error: None,
                            usage: None,
                        }))
                    })
                }),
            );
        }
        api.on(
            EventKind::SessionShutdown,
            Arc::new(|_event, ctx| {
                Box::pin(async move {
                    ctx.ui.set_status(STATUS_KEY, None);
                    dispose_shared_manager().await;
                    Ok(EventResult::None)
                })
            }),
        );
        let command_options = options;
        api.register_command(
            "lsp",
            Some("Inspect active LSP servers, install or warm up servers".to_owned()),
            Some("[status|install <id>|warmup <id>]".to_owned()),
            Arc::new(move |raw, ctx| {
                let manager = shared_manager(&command_options);
                let config = config.clone();
                let args = raw.trim().to_owned();
                Box::pin(async move {
                    if let Some(id) = args.strip_prefix("install") {
                        let id = id.trim();
                        if id.is_empty() {
                            ctx.ui.notify(
                                "Usage: /lsp install <serverId>",
                                NotificationType::Warning,
                            );
                        } else {
                            run_install(id, ctx).await;
                        }
                        return Ok(());
                    }
                    if let Some(id) = args.strip_prefix("warmup") {
                        let id = id.trim();
                        if id.is_empty() {
                            ctx.ui
                                .notify("Usage: /lsp warmup <serverId>", NotificationType::Warning);
                            return Ok(());
                        }
                        match merged_servers(&config)
                            .into_iter()
                            .find(|merged| merged.server.id == id)
                        {
                            Some(merged) => {
                                manager.warmup_client(&ctx.cwd, &merged.server);
                                ctx.ui.notify(
                                    &format!("Warming up '{id}' in background"),
                                    NotificationType::Info,
                                );
                            }
                            None => ctx.ui.notify(
                                &format!("Unknown server id '{id}'."),
                                NotificationType::Error,
                            ),
                        }
                        return Ok(());
                    }
                    if args == "status" {
                        let mut seen = Vec::new();
                        for merged in merged_servers(&config) {
                            if !seen.contains(&merged.server.id)
                                && crate::config::is_server_installed(
                                    &merged.server.command,
                                    &ctx.cwd,
                                )
                            {
                                seen.push(merged.server.id);
                            }
                        }
                        let summary = if seen.is_empty() {
                            "No installed LSP servers".to_owned()
                        } else {
                            format!("{} installed server(s): {}", seen.len(), seen.join(", "))
                        };
                        ctx.ui.notify(&summary, NotificationType::Info);
                        return Ok(());
                    }
                    let rows = manager.snapshot();
                    let summary = if rows.is_empty() {
                        "No active LSP servers".to_owned()
                    } else {
                        let lines: Vec<String> = rows
                            .iter()
                            .map(|row| {
                                let state = if row.initializing {
                                    "initializing"
                                } else if row.alive {
                                    "alive"
                                } else {
                                    "dead"
                                };
                                let via = if row.via_daemon { " via mhc-lsp" } else { "" };
                                format!(
                                    "{} {} ({state}{via}, refs {}, idle {}s) {}",
                                    row.server_id,
                                    row.root.display(),
                                    row.ref_count,
                                    row.idle_for.as_secs(),
                                    row.command.join(" ")
                                )
                            })
                            .collect();
                        format!("{} active:\n{}", rows.len(), lines.join("\n"))
                    };
                    ctx.ui.notify(&summary, NotificationType::Info);
                    Ok(())
                })
            }),
        );
    }
}

async fn run_install(id: &str, ctx: &maho_ext_api::ExtensionContext) {
    let Some((_, recipe)) = INSTALL_RECIPES.iter().find(|(key, _)| *key == id) else {
        if let Some(hint) = crate::config::install_hint(id) {
            ctx.ui.notify(
                &format!("No automated installer for '{id}'. Manual install: {hint}"),
                NotificationType::Warning,
            );
        } else if BUILTIN_SERVERS.iter().any(|(key, _, _)| *key == id) {
            ctx.ui.notify(
                &format!("No automated installer or hint for '{id}'."),
                NotificationType::Warning,
            );
        } else {
            ctx.ui.notify(
                &format!("Unknown server id '{id}'."),
                NotificationType::Error,
            );
        }
        return;
    };
    let Some((program, args)) = recipe.split_first() else {
        ctx.ui.notify(
            &format!("Invalid install recipe for '{id}'"),
            NotificationType::Error,
        );
        return;
    };
    ctx.ui
        .set_status(STATUS_KEY, Some(&format!("Installing {id}...")));
    let output = tokio::process::Command::new(program)
        .args(args.iter())
        .stdin(std::process::Stdio::null())
        .output()
        .await;
    ctx.ui.set_status(STATUS_KEY, None);
    match output {
        Err(error) => ctx
            .ui
            .notify(&format!("Install failed: {error}"), NotificationType::Error),
        Ok(output) if output.status.success() => ctx.ui.notify(
            &format!("Installed '{id}' successfully"),
            NotificationType::Info,
        ),
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let lines: Vec<&str> = stderr.trim().lines().collect();
            let tail = lines[lines.len().saturating_sub(3)..].join("\n");
            let code = output
                .status
                .code()
                .map_or_else(|| "null".to_owned(), |code| code.to_string());
            ctx.ui.notify(
                &format!("Install '{id}' failed (exit {code})\n{tail}"),
                NotificationType::Error,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn six_tools_with_upstream_names() {
        let tools = LspTools::new(
            LspManager::new(LspManagerOptions::default()),
            ConfigPaths::default(),
        );
        let definitions = tool_definitions(&tools, Path::new("/"));
        let names: Vec<&str> = definitions
            .iter()
            .map(|definition| definition.name.as_str())
            .collect();
        assert_eq!(
            names,
            [
                "lsp_diagnostics",
                "lsp_goto_definition",
                "lsp_find_references",
                "lsp_symbols",
                "lsp_prepare_rename",
                "lsp_rename"
            ]
        );
        assert_eq!(
            definitions[5].execution_mode,
            Some(ToolExecutionMode::Sequential)
        );
        assert_eq!(definitions[0].parameters["required"], json!(["filePath"]));
    }

    use crate::hooks::{HookFuture, PostMutationHook};
    use maho_ext_api::{EventBus, ExtensionRuntime, ExtensionSessionProfile, LoadedExtension};

    fn registered_with(flags: &[(&str, FlagValue)]) -> ExtensionApi {
        let dir = tempfile::tempdir().expect("cwd");
        let runtime = ExtensionRuntime::default().registration_scope();
        for (name, value) in flags {
            runtime.set_flag(name, value.clone());
        }
        let mut api = ExtensionApi::new(
            LoadedExtension::new(
                "<lsp-test>",
                dir.path().to_path_buf(),
                maho_ext_api::SourceInfo::default(),
            ),
            ExtensionSessionProfile::default(),
            EventBus::default(),
            runtime,
        );
        LspExtension {
            agent_dir: Some(dir.path().join("agent")),
            home: Some(dir.path().to_path_buf()),
            daemon: DaemonMode::Off,
            post_edit_diagnostics: true,
        }
        .register(&mut api);
        api
    }

    fn flag_names(api: &ExtensionApi) -> Vec<&str> {
        api.registered
            .flags
            .iter()
            .map(|flag| flag.name.as_str())
            .collect()
    }

    fn has_tool_result_handler(api: &ExtensionApi) -> bool {
        api.registered
            .handlers
            .get(&EventKind::ToolResult)
            .is_some_and(|handlers| !handlers.is_empty())
    }

    #[test]
    fn given_no_flags_when_registering_then_six_search_tools_and_the_post_edit_hook_exist() {
        let api = registered_with(&[]);
        assert_eq!(
            flag_names(&api),
            [TOOLS_ENABLED_FLAG, POST_EDIT_DIAGNOSTICS_FLAG]
        );
        let tools = &api.registered.tools;
        assert_eq!(tools.len(), 6);
        for tool in tools {
            let definition = &tool.definition;
            assert_eq!(definition.exposure, Some(ToolExposure::Search));
            assert_eq!(definition.search_group.as_deref(), Some(SEARCH_GROUP));
            assert_ne!(definition.allow_lazy_activation, Some(false));
            assert!(
                definition
                    .search_keywords
                    .as_ref()
                    .is_some_and(|keywords| !keywords.is_empty()),
                "{} has no search keywords",
                definition.name
            );
        }
        let diagnostics = tools[0].definition.search_keywords.clone().unwrap_or_default();
        assert!(diagnostics.iter().any(|keyword| keyword == "errors"));
        assert!(has_tool_result_handler(&api));
    }

    #[test]
    fn given_tools_flag_false_when_registering_then_only_the_two_flags_exist() {
        for value in [
            FlagValue::Boolean(false),
            FlagValue::String("false".into()),
            FlagValue::String("0".into()),
            FlagValue::String("OFF".into()),
            FlagValue::String("no".into()),
        ] {
            let api = registered_with(&[(TOOLS_ENABLED_FLAG, value.clone())]);
            assert_eq!(
                flag_names(&api),
                [TOOLS_ENABLED_FLAG, POST_EDIT_DIAGNOSTICS_FLAG],
                "{value:?}"
            );
            assert!(api.registered.tools.is_empty(), "{value:?}");
            assert!(
                api.registered
                    .handlers
                    .values()
                    .all(|handlers| handlers.is_empty()),
                "{value:?}"
            );
            assert!(api.registered.commands.is_empty(), "{value:?}");
        }
    }

    #[test]
    fn given_post_edit_flag_false_when_registering_then_tools_stay_without_the_hook() {
        let api = registered_with(&[(
            POST_EDIT_DIAGNOSTICS_FLAG,
            FlagValue::String("false".into()),
        )]);
        assert_eq!(api.registered.tools.len(), 6);
        assert!(!has_tool_result_handler(&api));
    }

    #[test]
    fn flag_values_other_than_the_off_words_keep_the_switch_on() {
        assert!(flag_enabled(None));
        assert!(flag_enabled(Some(FlagValue::Boolean(true))));
        assert!(flag_enabled(Some(FlagValue::String("true".into()))));
        assert!(flag_enabled(Some(FlagValue::String("yes".into()))));
        assert!(!flag_enabled(Some(FlagValue::String(" No ".into()))));
    }

    struct Recording(Arc<Mutex<Vec<String>>>);

    impl PostMutationHook for Recording {
        fn id(&self) -> &str {
            "recording"
        }
        fn after_mutation<'a>(&'a self, _mutation: &'a Mutation) -> HookFuture<'a, Option<String>> {
            lock(&self.0).push("chain".to_owned());
            Box::pin(async { None })
        }
    }

    #[tokio::test]
    async fn given_a_write_when_post_edit_runs_then_the_status_is_shown_before_the_chain() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let chain = HookChain::default().with_hook(Arc::new(Recording(Arc::clone(&calls))));
        let seen = Arc::clone(&calls);
        let status: ToolHookStatusUpdater =
            Arc::new(move |text: &str| lock(&seen).push(format!("status:{text}")));
        let mutation = Mutation {
            tool_name: "write".into(),
            tool_call_id: "call-1".into(),
            cwd: PathBuf::from("/"),
            files: vec!["a.rs".into()],
        };
        run_post_edit_chain(&chain, &mutation, Some(&status)).await;
        let calls = lock(&calls).clone();
        assert_eq!(calls.len(), 2);
        assert!(calls[0].starts_with("status:") && calls[0].len() > "status:".len());
        assert_eq!(calls[1], "chain");
    }
}
