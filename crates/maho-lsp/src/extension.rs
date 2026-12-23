//! LSP tools, `/lsp` command and post-edit diagnostics on the maho extension API.
use crate::config::{ConfigPaths, ignored_project_settings, merged_servers};
use crate::hooks::{HookChain, Mutation};
use crate::manager::{DaemonMode, LspManager, LspManagerOptions, default_daemon_mode};
use crate::post_edit::{LspDiagnosticsHook, MUTATION_TOOLS, extract_mutated_file_paths};
use crate::servers::{BUILTIN_SERVERS, INSTALL_RECIPES};
use crate::tools::{LspTools, ToolOutput, ToolSchema, call_tool, tool_schemas};
use maho_ext_api::{
    EventKind, EventResult, Extension, ExtensionApi, ExtensionContext, ExtensionEvent,
    ExtensionRuntime, FlagType, FlagValue, NotificationType, RegisteredTool, ToolCall, ToolContent,
    ToolContext, ToolDefinition, ToolError, ToolExecutionMode, ToolExposure, ToolHookStatusUpdater,
    ToolResult, ToolResultEventResult,
};
use maho_support::{ProgramSearch, spawn_program};
use std::ffi::OsString;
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
/// What a tool call or `/lsp` answers while [`TOOLS_ENABLED_FLAG`] is off.
pub const TOOLS_OFF: &str =
    "LSP is turned off for this session (--omo-senpi-lsp-tools-enabled=false).";

fn tools_enabled(runtime: &ExtensionRuntime) -> bool {
    flag_enabled(runtime.get_flag(TOOLS_ENABLED_FLAG))
}

/// Whether the person trusts the project a tool call runs in; a host that offers no extension
/// context counts as untrusted.
fn call_project_trusted(context: &dyn ToolContext) -> bool {
    context
        .as_any()
        .and_then(|any| any.downcast_ref::<ExtensionContext>())
        .is_some_and(ExtensionContext::is_project_trusted)
}

/// Startup notice for project settings [`merged_servers`] ignores.
fn ignored_settings_notice(path: &Path, ids: &[String], trusted: bool) -> String {
    let ids = ids.join(", ");
    let path = path.display();
    if trusted {
        format!(
            "lsp: ignored `command`/`env` of {ids} in project config {path}; only the user config (~/.omo/agent/lsp-client.json) can choose a server program or its environment"
        )
    } else {
        format!(
            "lsp: ignored the settings of {ids} in project config {path} because the project is not trusted; until it is, a project config can only disable servers, and server programs are not looked up in its node_modules/.bin"
        )
    }
}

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

    /// The config files for work in `cwd`, with the project's trust as the session sees it now.
    pub fn config_for(&self, cwd: &Path, project_trusted: bool) -> ConfigPaths {
        ConfigPaths::standard(cwd, self.agent_dir.as_deref(), self.home.as_deref())
            .with_project_trust(cwd, project_trusted)
    }
}

fn result(output: ToolOutput) -> ToolResult {
    ToolResult {
        content: vec![ToolContent::text(output.text)],
        details: Some(output.details),
        structured_content: None,
        is_error: None,
    }
}

/// One tool over the shared pool. Each call reads the on/off switch and the project's trust at
/// call time: flags given on the command line arrive after registration, and trust can change
/// during a session.
fn define(
    extension: &LspExtension,
    tools: &LspTools,
    runtime: &ExtensionRuntime,
    fallback_cwd: &Path,
    schema: ToolSchema,
) -> ToolDefinition {
    let extension = extension.clone();
    let tools = tools.clone();
    let runtime = runtime.clone();
    let fallback_cwd = fallback_cwd.to_path_buf();
    let name = schema.name;
    let mut definition = ToolDefinition::new(
        name,
        schema.description,
        schema.parameters,
        Arc::new(move |call: ToolCall<'_>| {
            let enabled = tools_enabled(&runtime);
            let (cwd, trusted) = match call.context {
                Some(context) => (context.cwd().to_path_buf(), call_project_trusted(context)),
                None => (fallback_cwd.clone(), false),
            };
            let tools = tools.with_config(extension.config_for(&cwd, trusted));
            let params = call.params.clone();
            let signal = call.signal.clone();
            Box::pin(async move {
                if !enabled {
                    return Err(ToolError::Message(TOOLS_OFF.to_owned()));
                }
                tokio::select! {
                    output = call_tool(&tools, &cwd, name, &params) => output
                        .map(result)
                        .map_err(|error| ToolError::Message(error.to_string())),
                    () = signal.cancelled() => Err(ToolError::Aborted),
                }
            })
        }),
    );
    definition.label = schema.label.to_owned();
    definition.exposure = Some(ToolExposure::Search);
    definition.search_group = Some(SEARCH_GROUP.to_owned());
    definition.allow_lazy_activation = Some(true);
    definition.search_keywords = Some(
        search_keywords(name)
            .iter()
            .map(|keyword| (*keyword).to_owned())
            .collect(),
    );
    if name == "lsp_rename" {
        definition.execution_mode = Some(ToolExecutionMode::Sequential);
    }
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

/// The six tool definitions over the shared pool in `tools`.
pub fn tool_definitions(
    extension: &LspExtension,
    tools: &LspTools,
    runtime: &ExtensionRuntime,
    cwd: &Path,
) -> Vec<ToolDefinition> {
    tool_schemas()
        .into_iter()
        .map(|schema| define(extension, tools, runtime, cwd, schema))
        .collect()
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

/// Takes the LSP tools out of the session's active set and out of lazy activation, so tool search
/// cannot bring them back while the switch is off.
fn withdraw_tools(runtime: &ExtensionRuntime, registered: Vec<RegisteredTool>) {
    let actions = match runtime.session_actions() {
        Ok(actions) => actions,
        Err(error) => {
            maho_ext_api::diagnostic(&format!("lsp: {}", error.message));
            return;
        }
    };
    let names: Vec<String> = registered
        .iter()
        .map(|tool| tool.definition.name.clone())
        .collect();
    for mut tool in registered {
        tool.definition.allow_lazy_activation = Some(false);
        if let Err(error) = actions.install_registered_tool(tool) {
            maho_ext_api::diagnostic(&format!("lsp: {}", error.message));
        }
    }
    let kept = match actions.get_active_tools() {
        Ok(active) => active
            .into_iter()
            .filter(|name| !names.contains(name))
            .collect(),
        Err(error) => {
            maho_ext_api::diagnostic(&format!("lsp: {}", error.message));
            return;
        }
    };
    if let Err(error) = actions.set_active_tools(kept) {
        maho_ext_api::diagnostic(&format!("lsp: {}", error.message));
    }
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
        // Untrusted until a call proves otherwise; every use resolves its own config.
        let tools = LspTools::new(shared_manager(&options), self.config_for(&api.cwd, false));
        for definition in tool_definitions(self, &tools, &api.runtime, &api.cwd) {
            if let Err(error) = api.try_register_tool(definition) {
                maho_ext_api::diagnostic(&format!("lsp: {error}"));
            }
        }
        // Flag values given on the command line are applied after registration, so a session that
        // starts with the tools switched off takes them out of the active set and out of lazy
        // activation here; the executors refuse to run while the switch is off in any case.
        let tool_names: Vec<String> = tool_schemas()
            .into_iter()
            .map(|schema| schema.name.to_owned())
            .collect();
        let registered_tools: Vec<RegisteredTool> = api
            .registered
            .tools
            .iter()
            .filter(|tool| tool_names.contains(&tool.definition.name))
            .cloned()
            .collect();
        let status = |options: LspManagerOptions,
                      runtime: ExtensionRuntime,
                      on_start: Option<(LspExtension, Vec<RegisteredTool>)>|
         -> maho_ext_api::ExtensionHandler {
            Arc::new(move |_event, ctx| {
                let manager = shared_manager(&options);
                let runtime = runtime.clone();
                let on_start = on_start.clone();
                Box::pin(async move {
                    if !tools_enabled(&runtime) {
                        if let Some((_, registered)) = on_start {
                            withdraw_tools(&runtime, registered);
                        }
                        return Ok(EventResult::None);
                    }
                    if let Some((extension, _)) = on_start {
                        let trusted = ctx.is_project_trusted();
                        let config = extension.config_for(&ctx.cwd, trusted);
                        for (path, ids) in ignored_project_settings(&config) {
                            maho_ext_api::diagnostic(&ignored_settings_notice(
                                &path, &ids, trusted,
                            ));
                        }
                    }
                    ctx.ui
                        .set_status(STATUS_KEY, status_text(&manager).as_deref());
                    Ok(EventResult::None)
                })
            })
        };
        api.on(
            EventKind::SessionStart,
            status(
                options.clone(),
                api.runtime.clone(),
                Some((self.clone(), registered_tools)),
            ),
        );
        api.on(
            EventKind::TurnEnd,
            status(options.clone(), api.runtime.clone(), None),
        );
        if self.post_edit_diagnostics && flag_enabled(api.get_flag(POST_EDIT_DIAGNOSTICS_FLAG)) {
            let hook_tools = tools.clone();
            let extension = self.clone();
            let runtime = api.runtime.clone();
            api.on(
                EventKind::ToolResult,
                Arc::new(move |event, ctx| {
                    let enabled = tools_enabled(&runtime)
                        && flag_enabled(runtime.get_flag(POST_EDIT_DIAGNOSTICS_FLAG));
                    let hook_tools = hook_tools.clone();
                    let extension = extension.clone();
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
                        let config = extension.config_for(&ctx.cwd, ctx.is_project_trusted());
                        let chain = HookChain::default().with_hook(Arc::new(LspDiagnosticsHook {
                            tools: hook_tools.with_config(config),
                        }));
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
        let command_extension = self.clone();
        let command_runtime = api.runtime.clone();
        api.register_command(
            "lsp",
            Some("Inspect active LSP servers, install or warm up servers".to_owned()),
            Some("[status|install <id>|warmup <id>]".to_owned()),
            Arc::new(move |raw, ctx| {
                let manager = shared_manager(&command_options);
                let enabled = tools_enabled(&command_runtime);
                let extension = command_extension.clone();
                let args = raw.trim().to_owned();
                Box::pin(async move {
                    if !enabled {
                        ctx.ui.notify(TOOLS_OFF, NotificationType::Warning);
                        return Ok(());
                    }
                    let config = extension.config_for(&ctx.cwd, ctx.is_project_trusted());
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
                                && crate::config::is_server_installed(&merged.server, &ctx.cwd)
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

/// `program` as a spawnable command: `npm` and `gem` are `.cmd`/`.bat` files on Windows.
fn install_command(
    program: &str,
    args: &[&str],
    env: &dyn Fn(&str) -> Option<OsString>,
) -> tokio::process::Command {
    let search = ProgramSearch {
        env,
        cwd: Path::new("."),
        windows: cfg!(windows),
    };
    let mut command = tokio::process::Command::new(spawn_program(program, &search));
    command.args(args).stdin(std::process::Stdio::null());
    command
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
    let output = install_command(program, args, &|name| std::env::var_os(name))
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
    use serde_json::json;

    #[test]
    fn six_tools_with_upstream_names() {
        let tools = LspTools::new(
            LspManager::new(LspManagerOptions::default()),
            ConfigPaths::default(),
        );
        let definitions = tool_definitions(
            &LspExtension::default(),
            &tools,
            &ExtensionRuntime::default(),
            Path::new("/"),
        );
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

    // M-68: npm is `npm.cmd` on Windows.
    #[cfg(windows)]
    #[tokio::test]
    async fn given_npm_as_a_cmd_file_when_installing_then_it_runs_with_its_arguments() {
        let bin = tempfile::tempdir().expect("bin");
        crate::config::test_support::plant_program(bin.path(), "npm", "", "echo ran %1 %2");
        let env = |name: &str| (name == "PATH").then(|| bin.path().as_os_str().to_owned());
        let output = install_command("npm", &["install", "-g"], &env)
            .output()
            .await
            .expect("npm.cmd starts");
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "ran install -g"
        );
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
        let diagnostics = tools[0]
            .definition
            .search_keywords
            .clone()
            .unwrap_or_default();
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

    use maho_ext_api::{
        AbortSignal, BuildSystemPromptOptions, ComponentFactory, CustomUiOptions, ExtensionFuture,
        ExtensionMode, ExtensionUi, ExtensionUiDialogOptions, ExtensionWidgetOptions, Model,
        ModelRegistry, SessionEntry, SessionManager, Theme, ToolSessionManager, UiFuture,
        WidgetContent,
    };
    use serde_json::Value;

    struct Session;
    impl ToolSessionManager for Session {
        fn session_id(&self) -> &str {
            "s"
        }
        fn session_file(&self) -> Option<&Path> {
            None
        }
    }
    impl SessionManager for Session {
        fn get_entries(&self) -> Vec<SessionEntry> {
            Vec::new()
        }
        fn get_branch(&self) -> Vec<SessionEntry> {
            Vec::new()
        }
        fn get_leaf_id(&self) -> Option<String> {
            None
        }
        fn get_session_name(&self) -> Option<String> {
            None
        }
    }
    struct Registry;
    impl ModelRegistry for Registry {
        fn get_all(&self) -> Vec<Model> {
            Vec::new()
        }
        fn get_available(&self) -> Vec<Model> {
            Vec::new()
        }
        fn find(&self, _: &str, _: &str) -> Option<Model> {
            None
        }
        fn has_configured_auth(&self, _: &Model) -> bool {
            false
        }
        fn get_api_key_for_provider<'a>(
            &'a self,
            _: &'a str,
        ) -> ExtensionFuture<'a, Option<String>> {
            Box::pin(async { Ok(None) })
        }
    }
    /// Records every notification.
    #[derive(Default)]
    struct Ui(Mutex<Vec<(String, NotificationType)>>);
    impl ExtensionUi for Ui {
        fn select<'a>(
            &'a self,
            _: &'a str,
            _: &'a [String],
            _: ExtensionUiDialogOptions,
        ) -> UiFuture<'a, Option<String>> {
            Box::pin(async { None })
        }
        fn confirm<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
            _: ExtensionUiDialogOptions,
        ) -> UiFuture<'a, bool> {
            Box::pin(async { false })
        }
        fn input<'a>(
            &'a self,
            _: &'a str,
            _: Option<&'a str>,
            _: ExtensionUiDialogOptions,
        ) -> UiFuture<'a, Option<String>> {
            Box::pin(async { None })
        }
        fn notify(&self, message: &str, kind: NotificationType) {
            lock(&self.0).push((message.to_owned(), kind));
        }
        fn set_status(&self, _: &str, _: Option<&str>) {}
        fn set_widget(&self, _: &str, _: Option<WidgetContent>, _: ExtensionWidgetOptions) {}
        fn set_header(&self, _: Option<ComponentFactory>) {}
        fn set_footer(&self, _: Option<ComponentFactory>) {}
        fn set_title(&self, _: &str) {}
        fn paste_to_editor(&self, _: &str) {}
        fn set_editor_text(&self, _: &str) {}
        fn get_editor_text(&self) -> String {
            String::new()
        }
        fn custom(&self, _: ComponentFactory, _: CustomUiOptions) -> ExtensionFuture<'_, Value> {
            Box::pin(async { Err("UI unavailable".into()) })
        }
        fn theme(&self) -> Theme {
            Theme::default()
        }
    }

    fn context(cwd: &Path, ui: Arc<Ui>, trusted: bool) -> ExtensionContext {
        ExtensionContext {
            ui,
            mode: ExtensionMode::Tui,
            has_ui: true,
            cwd: cwd.to_path_buf(),
            agent_dir: cwd.join("agent"),
            session_manager: Arc::new(Session),
            model_registry: Arc::new(Registry),
            model: None,
            thinking_level: None,
            service_tier: None,
            effective_service_tier: None,
            scoped_models: Vec::new(),
            goal_store_file: None,
            loaded_extension_paths: Vec::new(),
            signal: None,
            steering_signal: None,
            is_idle_fn: Arc::new(|| true),
            wait_for_idle_fn: Arc::new(|| Box::pin(async {})),
            is_project_trusted_fn: Arc::new(move || trusted),
            is_compacting_fn: Arc::new(|| false),
            get_system_prompt_fn: Arc::new(String::new),
            get_system_prompt_options_fn: Arc::new(BuildSystemPromptOptions::default),
            registered_mcp_servers: Vec::new(),
            update_tool_hook_status: None,
            idle_coordinator: None,
            logger: None,
            defer_macrotask: None,
            compaction_signal: Default::default(),
        }
    }

    // RevTools #3: the switch given on the command line lands after registration; a tool call
    // must still honour it.
    #[tokio::test]
    async fn given_the_tools_flag_turned_off_after_registration_when_a_tool_runs_then_it_refuses() {
        let api = registered_with(&[]);
        assert_eq!(api.registered.tools.len(), 6);
        api.set_flag(TOOLS_ENABLED_FLAG, FlagValue::String("false".into()));
        let dir = tempfile::tempdir().expect("cwd");
        let ctx = context(dir.path(), Arc::new(Ui::default()), true);
        for tool in &api.registered.tools {
            let outcome = (tool.definition.execute)(ToolCall {
                id: "call-1",
                params: json!({"filePath": "a.no-such-language", "line": 1, "character": 0, "newName": "b", "query": "x"}),
                signal: AbortSignal::default(),
                on_update: None,
                context: Some(&ctx),
            })
            .await;
            assert!(
                matches!(&outcome, Err(ToolError::Message(text)) if text == TOOLS_OFF),
                "{} ran with the switch off",
                tool.definition.name
            );
        }
    }

    async fn run_lsp_command(api: &ExtensionApi, args: &str) -> Vec<(String, NotificationType)> {
        let command = api
            .registered
            .commands
            .iter()
            .find(|command| command.name == "lsp")
            .expect("/lsp registered");
        let dir = tempfile::tempdir().expect("cwd");
        let ui = Arc::new(Ui::default());
        let ctx = context(dir.path(), Arc::clone(&ui), true);
        (command.handler)(args, &ctx).await.expect("/lsp");
        lock(&ui.0).clone()
    }

    // RevTools #3: `/lsp` (which can install and start servers) honours the switch at call time.
    #[tokio::test]
    async fn given_the_tools_flag_turned_off_after_registration_when_lsp_runs_then_it_only_says_so()
    {
        let api = registered_with(&[]);
        api.set_flag(TOOLS_ENABLED_FLAG, FlagValue::Boolean(false));
        for args in ["status", "warmup zls", "install zls", ""] {
            assert_eq!(
                run_lsp_command(&api, args).await,
                vec![(TOOLS_OFF.to_owned(), NotificationType::Warning)],
                "/lsp {args}"
            );
        }
    }

    #[tokio::test]
    async fn given_the_tools_flag_on_when_lsp_status_runs_then_it_reports_servers() {
        let api = registered_with(&[]);
        let notes = run_lsp_command(&api, "status").await;
        assert_eq!(notes.len(), 1);
        assert_ne!(notes[0].0, TOOLS_OFF);
        assert_eq!(notes[0].1, NotificationType::Info);
    }
}
