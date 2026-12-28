//! Concrete default factories shared by print, RPC and interactive startup.
use maho_ext_api::{Extension, ExtensionActions, ExtensionApi, ExtensionFailure};
use maho_ext_host::loader::{NativeAsyncExtensionFactory, NativeExtensionFactory};
use std::{rc::Rc, sync::Arc};

pub fn configure_rpc_html_theme_with_paths(
    session: &maho_core::agent_session::AgentSession,
    theme_paths: Vec<std::path::PathBuf>,
) {
    let agent_dir = std::path::PathBuf::from(session.agent_dir());
    let (registered, diagnostics) = super::startup_ui::load_theme_resources(
        theme_paths,
        maho_interactive::theme::detect_color_mode(),
    );
    for diagnostic in diagnostics {
        maho_core::output_guard::maho_write_stderr(&format!("{}\n", diagnostic.message));
    }
    let themes_dir = agent_dir.join("themes");
    let config_theme = session
        .with_settings_manager(|manager| manager.get_string("theme"))
        .unwrap_or_else(|| "dark".into());
    let colorfgbg = std::env::var("COLORFGBG").ok();
    let session_ref = session.weak_accessor();
    // senpi builds the export renderer with `getToolDefinition`, whose built-in `grep`/`find`
    // definitions carry their renderers.
    session.set_html_built_in_tool_renderers(Arc::new(|name: &str| {
        maho_interactive::tools::renderers::built_in_export_renderers(name)
    }));
    session.set_html_theme_resolver(Arc::new(move |requested| {
        let terminal_theme =
            maho_interactive::theme::detection::detect_terminal_background_from_env(
                colorfgbg.as_deref(),
            )
            .theme;
        let mut registry = maho_interactive::theme::registry::ThemeRegistry::new(
            themes_dir.clone(),
            "dark",
            maho_interactive::theme::detect_color_mode(),
        )
        .map_err(|error| error.to_string())?;
        // senpi `extendResources`: themes an extension discovered join the registered set.
        let discovered = session_ref()
            .map(|session| session.discovered_theme_paths())
            .unwrap_or_default();
        let (discovered, _) = super::startup_ui::load_theme_resources(
            discovered.into_iter().map(std::path::PathBuf::from),
            maho_interactive::theme::detect_color_mode(),
        );
        let mut themes = registered.clone();
        for theme in discovered {
            if !themes.iter().any(|known| known.name == theme.name) {
                themes.push(theme);
            }
        }
        registry
            .set_registered_themes(themes)
            .map_err(|error| error.to_string())?;
        // senpi `exportToHtml`: the first of the requested and configured themes that resolves;
        // when neither does, the export falls back to the default (terminal background) theme.
        let theme = [requested, Some(config_theme.as_str())]
            .into_iter()
            .flatten()
            .filter_map(|setting| {
                maho_interactive::theme::resolve_theme_setting(Some(setting), terminal_theme)
            })
            .find_map(|name| registry.load_theme(name).ok());
        let theme = match theme {
            Some(theme) => theme,
            None => registry
                .load_theme(terminal_theme.name())
                .map_err(|error| error.to_string())?,
        };
        let api_theme = maho_interactive::interactive_extension_ui::extension_theme(&theme);
        Ok((
            api_theme,
            Some((theme.resolved_colors(), theme.export_colors().clone())),
        ))
    }));
}

/// senpi `getDefaultSourceInfoForPath` (resource-loader.ts:1146-1153) and `createExtension`
/// (extensions/loader.ts:741-745): a `<builtin:...>` extension is a system-scope top-level resource.
pub fn builtin_source_info(path: &str) -> maho_ext_api::SourceInfo {
    maho_ext_api::SourceInfo {
        path: path.to_owned(),
        source: "builtin".into(),
        scope: maho_ext_api::SourceScope::System,
        origin: maho_ext_api::SourceOrigin::TopLevel,
        base_dir: None,
    }
}

fn factory<E: Extension + 'static>(name: &str, extension: E) -> NativeExtensionFactory {
    let path = format!("<builtin:{name}>");
    NativeExtensionFactory {
        source_info: builtin_source_info(&path),
        path,
        extension: Box::new(extension),
    }
}

/// Startup config notices (migration + load diagnostics), the config hot-reload watch,
/// the session-start model profile and the LSP tools (`maho-lsp`, linking through the `mhc-lsp`
/// daemon when it sits beside the executable), the subagent delegation tools (`maho-task`),
/// long-term memory (`maho-memory`), the browser/computer-use tools (`maho-browser`) and telemetry
/// (`maho-telemetry`: local usage ledger, opt-in OTLP export) and the read-only git tools
/// (`maho-git`); delegated tasks can run isolated (`maho-isolation`) and as teams with tmux/cmux
/// panes (`maho-team`); skill support (`maho-skills`: bundled root, `disabled_skills`, the `skill`
/// tool, `/skill`), the builtin MCP servers (`maho-mcp-builtins`) and the session gateway
/// (`maho-gateway`: `session_list`/`session_send`, inbox delivery) and project context files
/// (`maho-context-files`: `/init-deep`, session-start suggestion), the post-edit comment checker
/// (`maho-ext-pi-comment-checker` builtin) and the in-session onboarding tour (`maho-onboarding`:
/// `--onboard`, the `onboarding_*` tools, `omo.onboarding.*` RPCs).
pub fn mit_config_factories() -> Vec<NativeExtensionFactory> {
    vec![
        factory("legacy-switches", super::legacy_switches::LegacySwitches),
        factory("config-notices", maho_config::ext::ConfigNotices::default()),
        factory(
            "config-hot-reload",
            maho_config::ext::ConfigHotReload::default(),
        ),
        factory("model-profile", maho_model_select::ModelProfileExtension),
        factory(
            "format",
            maho_format::FormatExtension::from_env(Some(std::path::PathBuf::from(
                maho_core::config::get_agent_dir(),
            ))),
        ),
        factory(
            "lsp",
            maho_lsp::extension::LspExtension::from_env(Some(std::path::PathBuf::from(
                maho_core::config::get_agent_dir(),
            ))),
        ),
        factory("task", super::delegation::extension()),
        factory(
            "workpool",
            maho_workpool::WorkerExtension {
                agent_dir: std::path::PathBuf::from(maho_core::config::get_agent_dir()),
                tasks: Some(super::delegation::extension()),
            },
        ),
        factory("agy-tools", super::delegation::agy_tools()),
        factory("memory", super::long_term_memory::extension()),
        factory("brand-badge", super::brand_badge::BrandBadge::default()),
        factory("browser", super::browser_automation::extension()),
        factory("telemetry", super::usage_stats::extension()),
        factory("git", super::git_tools::extension()),
        factory("skills", super::skill_library::extension()),
        factory(
            "claude-compat",
            maho_skills::ClaudeCompatExtension::from_env(),
        ),
        factory(
            "skill-pointers",
            maho_skills::SkillPointerExtension::from_env(),
        ),
        mit_keyword_factory(maho_config::process_env()),
        factory("mcp-builtins", super::builtin_mcp::extension()),
        factory("git-bash", maho_git_bash::GitBashMcpExtension),
        factory("ast-grep", maho_ast_grep::AstGrepExtension),
        factory("gateway", super::session_gateway::extension()),
        factory("context-files", super::project_context::extension()),
        factory("approval-gates", maho_approval_gates::ApprovalGates),
        factory(
            "side-panel",
            maho_side_panel::SidePanelExtension {
                memory: Some(std::sync::Arc::new(|cwd: &std::path::Path| {
                    maho_memory::panel_status::panel_status(cwd).map(|status| {
                        maho_side_panel::MemoryInfo {
                            identity: status.identity,
                            rows: status.rows,
                        }
                    })
                })),
                usage: Some(maho_side_panel::subscription_usage_reader()),
                ..maho_side_panel::SidePanelExtension::default()
            },
        ),
        factory(
            "feedback",
            maho_feedback::FeedbackExtension::with_product_version(
                option_env!("MHC_BUILD_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")),
            ),
        ),
        factory(
            "x-search",
            maho_x_search::XSearchExtension::new(maho_core::config::get_agent_dir()),
        ),
        factory("eni", maho_ext_eni::EniExtension::new()),
        factory("comment-checker", builtin_comment_checker()),
        factory("onboarding", super::onboarding_tour::extension()),
        factory(
            "app-toolkits",
            maho_browser::app_toolkits::AppToolkitsExtension::default(),
        ),
        factory("ulw-loop", maho_ulw_session::UlwLoopExtension::default()),
        factory(
            "ulw-execute-continuation",
            maho_ulw_session::PlanContinuationExtension::default(),
        ),
        factory(
            "claim-receipt",
            maho_ultrawork::receipts::ReceiptCheckExtension::default(),
        ),
        factory("fallback-architect", super::fallback_architect::extension()),
    ]
}

/// The default post-edit comment checker. It stands down when the user-installed
/// `pi-comment-checker` port is active and honours `comment_checker.enabled` per working directory.
fn builtin_comment_checker() -> maho_ext_pi_comment_checker::BuiltinCommentChecker {
    let agent_dir = std::path::PathBuf::from(maho_core::config::get_agent_dir());
    let user_port_installed = super::extension_registry::installed_user_extension_ids(&agent_dir)
        .contains("pi-comment-checker");
    let env = maho_config::process_env();
    maho_ext_pi_comment_checker::BuiltinCommentChecker::from_env(
        user_port_installed,
        Arc::new(move |cwd: &std::path::Path| {
            maho_ext_pi_comment_checker::builtin::enabled_in(
                &maho_config::load_native(cwd, &env).view,
            )
        }),
    )
}

/// Whether the process is a delegated child that must not arm the keyword engine from its own
/// prompt (task-integration.md §11); the rule is shared with the skill pointers.
fn delegated_child(env: &maho_config::Env) -> bool {
    maho_ultrawork::switches::delegated_child(|name| env.get(name).cloned())
}

fn mit_keyword_factory(env: maho_config::Env) -> NativeExtensionFactory {
    let delegated = delegated_child(&env);
    factory(
        "ultrawork",
        maho_ultrawork::UltraworkExtension::default().with_keyword_policy(
            move |cwd| {
                let options = maho_config::LoadOptions::new(cwd).with_env(env.clone());
                maho_ultrawork::keyword_activation_allowed(&maho_config::load(&options).view)
            },
            delegated,
        ),
    )
}

pub fn async_factories(factories: Vec<NativeExtensionFactory>) -> Vec<NativeAsyncExtensionFactory> {
    factories
        .into_iter()
        .map(|factory| {
            let extension: Arc<dyn Extension> = Arc::from(factory.extension);
            NativeAsyncExtensionFactory {
                path: factory.path,
                source_info: factory.source_info,
                factory: Arc::new(move |api| {
                    extension.register(api);
                    Box::pin(async { Ok(()) })
                }),
            }
        })
        .collect()
}

/// Builtin ids the settings selection filters besides senpi's builtins: the bundled `codemode`
/// and the delegation factories (`task` with its addons, the worker-side `workpool`).
const SELECTABLE_MIT_IDS: &[&str] = &["codemode", "task", "workpool"];

/// The long-term memory engine's builtin id. The denylist turns it off; an allowlist does not need
/// to name it, because allowlists written while it was unselectable must not lose memory.
const MEMORY_ID: &str = "memory";

/// The builtins that connect to MCP servers or declare them: the client (configured, plugin, skill
/// and `--mcp-config` servers), then the declarations of context7 and grep_app, ast_grep and git_bash.
const MCP_IDS: &[&str] = &["mcp", "mcp-builtins", "ast-grep", "git-bash"];

/// The launch flags that leave extensions out of one run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExtensionSwitches {
    /// `--no-extensions`: no extension discovery; builtins and `-e` paths stay.
    pub no_extensions: bool,
    /// `--no-memory`: no long-term memory engine.
    pub no_memory: bool,
    /// `--no-memory-lanes`: no memory lane reads this run or what it starts.
    pub no_memory_lanes: bool,
    /// `--no-mcp`: no MCP client and no builtin MCP server.
    pub no_mcp: bool,
}

/// Puts `--no-memory` and `--no-mcp` on the extension runtime, where every session this one starts
/// reads the mode it inherits (`ChildPermissions::read`), and marks each session that is not saved,
/// so the sessions it starts, which have files of their own, start no memory lane either.
struct InheritedSwitches(ExtensionSwitches);

impl Extension for InheritedSwitches {
    fn register(&self, api: &mut ExtensionApi) {
        for (flag, set) in [
            (maho_ext_api::NO_MEMORY_FLAG, self.0.no_memory),
            (maho_ext_api::NO_MCP_FLAG, self.0.no_mcp),
        ] {
            if set {
                api.set_flag(flag, maho_ext_api::FlagValue::Boolean(true));
            }
        }
        // Decided at every start: `/resume` can replace an unsaved session by a saved one.
        let (runtime, inherited) = (api.runtime.clone(), self.0.no_memory_lanes);
        api.on(
            maho_ext_api::EventKind::SessionStart,
            Arc::new(move |_event, ctx| {
                let unsaved = inherited || ctx.session_manager.session_file().is_none();
                runtime.set_flag(
                    maho_ext_api::NO_MEMORY_LANES_FLAG,
                    maho_ext_api::FlagValue::Boolean(unsaved),
                );
                Box::pin(async { Ok(maho_ext_api::EventResult::None) })
            }),
        );
    }
}

/// senpi `getActiveBuiltinExtensionIds` (`resource-loader.ts`): the settings allowlist
/// (`enabledBuiltinExtensions`) and denylist (`disabledBuiltinExtensions`) over the pinned builtin
/// ids and the bundled `codemode` extension.
pub struct BuiltinExtensionSelection {
    pub enabled: Option<Vec<String>>,
    pub disabled: Vec<String>,
}

impl BuiltinExtensionSelection {
    pub fn from_settings(settings: &maho_core::settings_manager::SettingsManager) -> Self {
        Self {
            enabled: settings.get_enabled_builtin_extensions(),
            disabled: settings.get_disabled_builtin_extensions(),
        }
    }

    /// Whether `id` loads; ids outside senpi's builtin and bundled sets are never filtered, except
    /// the delegation factories `task` and `workpool` (task-integration.md §15) and, by the
    /// denylist only, `memory`.
    pub fn is_active(&self, id: &str) -> bool {
        let disabled = self.disabled.iter().any(|candidate| candidate == id);
        if id == MEMORY_ID {
            return !disabled;
        }
        if !super::extension_registry::BUILTIN_EXTENSION_IDS.contains(&id)
            && !SELECTABLE_MIT_IDS.contains(&id)
        {
            return true;
        }
        self.enabled
            .as_ref()
            .is_none_or(|enabled| enabled.iter().any(|candidate| candidate == id))
            && !disabled
    }
}

fn builtin_id(path: &str) -> Option<&str> {
    path.strip_prefix("<builtin:")
        .and_then(|path| path.strip_suffix('>'))
}

/// Every builtin factory a runtime mounts, OAuth provider lanes included, filtered by the settings
/// selection and sorted into senpi's resource-loader order: `builtinExtensions` (MCP last), the bundled
/// and inline factories, then the global defaults senpi loads through `<agentDir>/extensions` shims.
pub fn assembled_factories(
    widget_sender: tokio::sync::mpsc::UnboundedSender<
        maho_interactive::interactive_extension_ui::UiRequest,
    >,
    parent: TaskParent,
    settings: &maho_core::settings_manager::SettingsManager,
    cwd: &std::path::Path,
    agent_dir: &str,
) -> Vec<NativeAsyncExtensionFactory> {
    assembled_factories_with_mcp_registry(
        widget_sender,
        parent,
        McpRegistryBinding::session_owned(),
        settings,
        cwd,
        agent_dir,
    )
}

/// The MCP connection registry a runtime's MCP extension leases from, and who owns it.
#[derive(Clone)]
pub struct McpRegistryBinding {
    registry: Arc<maho_ext_mcp::host_registry::HostMcpRegistry>,
    /// The sessions of this process own the registry: a quit or a reload disposes it (upstream
    /// `shouldDisposeMcpService`). A host-shared registry outlives every session.
    session_owned: bool,
}
impl McpRegistryBinding {
    /// A registry the sessions own. One binding is passed to the startup factories and to the
    /// runtime factory every session replacement rebuilds them with, so `/new`, `/resume` and
    /// `/fork` lease from the same registry (upstream's process-wide MCP service).
    pub fn session_owned() -> Self {
        Self {
            registry: Arc::default(),
            session_owned: true,
        }
    }
    /// senpi `resource-loader` `mcpRegistry`: the one registry a multi-session host shares.
    pub fn host_shared(registry: Arc<maho_ext_mcp::host_registry::HostMcpRegistry>) -> Self {
        Self {
            registry,
            session_owned: false,
        }
    }
}

/// senpi `resource-loader` `mcpRegistry`: a multi-session host passes its one shared
/// `HostMcpRegistry` so every session leases the same MCP connections.
pub fn assembled_factories_with_mcp_registry(
    widget_sender: tokio::sync::mpsc::UnboundedSender<
        maho_interactive::interactive_extension_ui::UiRequest,
    >,
    parent: TaskParent,
    mcp_registry: McpRegistryBinding,
    settings: &maho_core::settings_manager::SettingsManager,
    cwd: &std::path::Path,
    agent_dir: &str,
) -> Vec<NativeAsyncExtensionFactory> {
    let mut assembled = factories_with_mcp_registry(widget_sender, parent.clone(), mcp_registry);
    // This process paints for an agy session, whose `generate_image` has the same name.
    if maho_ext_agy_tools::paints() {
        assembled.retain(|factory| builtin_id(&factory.path) != Some("imagegen"));
    }
    // Registers nothing unless the session context asks for `supervisor_tools = "work"`.
    assembled.push(super::supervisor_work_tools::supervisor_work_tools_factory());
    // The builtins mount alone; the clean-room config and model-profile extensions
    // (`maho-config`, `maho-model-select`) extend them.
    {
        drop(parent);
        assembled.extend(async_factories(mit_config_factories()));
    }
    assembled.extend(super::oauth_providers::runtime_oauth_factories(
        settings, cwd, agent_dir,
    ));
    let agent_dir_path = std::path::Path::new(agent_dir);
    if let Err(error) =
        super::global_default_shims::ensure_global_default_extensions(agent_dir_path)
    {
        maho_core::output_guard::maho_write_stderr(&format!(
            "Could not write default extension shims: {error}\n"
        ));
    }
    let active_defaults =
        super::global_default_shims::active_global_default_extension_ids(agent_dir_path);
    assembled.retain(|factory| {
        let id = builtin_id(&factory.path);
        !id.is_some_and(|id| {
            super::extension_registry::GLOBAL_DEFAULT_EXTENSION_IDS.contains(&id)
                && !active_defaults.contains(id)
        })
    });
    let paths: std::collections::BTreeSet<_> = assembled
        .iter()
        .map(|factory| factory.path.clone())
        .collect();
    let native = super::extension_registry::native_extension_factories_for(agent_dir_path)
        .into_iter()
        .filter(|factory| !paths.contains(&factory.path))
        .collect();
    assembled.extend(async_factories(native));
    // senpi `getHarnessExtensionSourceInfo` (resource-loader.ts:1472-1480): the global defaults load
    // through generated `<agentDir>/extensions` shims, a system-scope builtin based there.
    for factory in &mut assembled {
        if builtin_id(&factory.path)
            .is_some_and(|id| super::extension_registry::GLOBAL_DEFAULT_EXTENSION_IDS.contains(&id))
        {
            factory.source_info.base_dir = Some(
                agent_dir_path
                    .join("extensions")
                    .to_string_lossy()
                    .into_owned(),
            );
        }
    }
    let selection = BuiltinExtensionSelection::from_settings(settings);
    assembled.retain(|factory| builtin_id(&factory.path).is_none_or(|id| selection.is_active(id)));
    // senpi `loadFinalExtensionSet` (resource-loader.ts:902-903, :933-949): builtin and inline
    // factories come first, then the path-loaded extensions, where the global defaults load through
    // their generated `<agentDir>/extensions/<id>` shims.
    assembled.sort_by_key(|factory| {
        let id = builtin_id(&factory.path);
        let builtin_count = super::extension_registry::BUILTIN_EXTENSION_IDS.len();
        if id
            .is_some_and(|id| super::extension_registry::GLOBAL_DEFAULT_EXTENSION_IDS.contains(&id))
        {
            builtin_count + 1
        } else {
            id.and_then(|id| {
                super::extension_registry::BUILTIN_EXTENSION_IDS
                    .iter()
                    .position(|candidate| *candidate == id)
            })
            .unwrap_or(builtin_count)
        }
    });
    assembled
}

/// senpi `noExtensions` (resource-loader.ts:701-703): only CLI paths load, so the auto-discovered
/// global default shims and the linked user ports are dropped; builtins and inline factories stay.
pub fn retain_no_extensions_factories(factories: &mut Vec<NativeAsyncExtensionFactory>) {
    factories.retain(|factory| {
        factory.source_info.source != "user"
            && !builtin_id(&factory.path).is_some_and(|id| {
                super::extension_registry::GLOBAL_DEFAULT_EXTENSION_IDS.contains(&id)
            })
    });
}

/// Applies `--no-memory` and `--no-mcp`: the named builtins never mount, so nothing of theirs runs.
fn apply_builtin_switches(
    factories: &mut Vec<NativeAsyncExtensionFactory>,
    switches: ExtensionSwitches,
) {
    factories.retain(|factory| {
        !builtin_id(&factory.path).is_some_and(|id| {
            (switches.no_memory && id == MEMORY_ID) || (switches.no_mcp && MCP_IDS.contains(&id))
        })
    });
    factories.extend(async_factories(vec![factory(
        "inherited-switches",
        InheritedSwitches(switches),
    )]));
}

/// senpi resource-loader order after the builtins: discovered user/settings/`-e` extensions are
/// appended last. `--no-extensions` keeps only the `-e` paths (senpi `noExtensions` skips user and
/// settings paths, never builtins; explicit `-e` entries, including `builtin:<id>` linked entries
/// such as `builtin:task-member`, still load). Extensions that cannot load are returned beside the
/// factories: senpi `collectExtensionLoadDiagnostics` (main.ts:129-136) reports them as warnings and continues.
pub async fn with_user_extensions(
    mut factories: Vec<NativeAsyncExtensionFactory>,
    settings: &mut maho_core::settings_manager::SettingsManager,
    cwd: &str,
    agent_dir: &str,
    cli_extension_paths: &[String],
    switches: ExtensionSwitches,
) -> Result<
    (
        Vec<NativeAsyncExtensionFactory>,
        Vec<super::user_extensions::UserExtensionError>,
    ),
    String,
> {
    if switches.no_extensions {
        retain_no_extensions_factories(&mut factories);
    }
    apply_builtin_switches(&mut factories, switches);
    let discovery = super::user_extensions::resolve_and_discover(
        settings,
        cwd,
        agent_dir,
        cli_extension_paths,
        switches.no_extensions,
    )
    .await
    .map_err(|error| error.to_string())?;
    // Discovery applies the settings overrides, package filters and project scope, so it decides
    // which linked user ports load; each registers once, with the discovered provenance.
    factories.retain(|factory| !factory.path.starts_with("<user:"));
    factories.extend(discovery.factories);
    Ok((factories, discovery.errors))
}

/// senpi `collectExtensionLoadDiagnostics` message for one extension that could not load.
pub fn extension_load_failure_message(path: &str, error: &str) -> String {
    format!("Failed to load extension \"{path}\": {error}")
}

/// senpi `with_user_extensions` failures as runner load errors (reload has no startup warning list).
fn user_extension_load_error(
    error: super::user_extensions::UserExtensionError,
) -> maho_ext_api::ExtensionError {
    maho_ext_api::ExtensionError {
        error: extension_load_failure_message(&error.path, &error.message),
        extension_path: error.path,
        event: "load".into(),
        stack: None,
    }
}

/// senpi `AgentSession.reload` -> `_resourceLoader.reload()` (resource-loader.ts:613-708) ->
/// `_buildRuntime`: every extension-runner recreate re-reads settings, re-applies the builtin
/// selection and global-default shims, re-resolves packages and user extensions, then loads the
/// final set. The factory list captured at startup is never reused.
pub fn reloading_runtime_factory(
    widget_sender: tokio::sync::mpsc::UnboundedSender<
        maho_interactive::interactive_extension_ui::UiRequest,
    >,
    parent: TaskParent,
    mcp_registry: McpRegistryBinding,
    cli_extension_paths: Vec<String>,
    switches: ExtensionSwitches,
    profile: maho_ext_api::ExtensionSessionProfile,
) -> maho_ext_host::runner::RuntimeFactory {
    Arc::new(move |context| {
        let cwd = context.cwd.to_string_lossy().into_owned();
        let agent_dir = context.agent_dir.to_string_lossy().into_owned();
        let mut settings = maho_core::settings_manager::SettingsManager::create(
            &cwd,
            &agent_dir,
            &maho_core::config::home_dir(),
            (context.is_project_trusted_fn)(),
        );
        let factories = assembled_factories_with_mcp_registry(
            widget_sender.clone(),
            parent.clone(),
            mcp_registry.clone(),
            &settings,
            std::path::Path::new(&cwd),
            &agent_dir,
        );
        let (cli_extension_paths, profile) = (cli_extension_paths.clone(), profile.clone());
        Box::pin(async move {
            let (factories, errors) = with_user_extensions(
                factories,
                &mut settings,
                &cwd,
                &agent_dir,
                &cli_extension_paths,
                switches,
            )
            .await
            .map_err(ExtensionFailure::new)?;
            let mut runner = maho_ext_host::runner::ExtensionRunner::from_async_factories(
                factories, context, profile,
            )
            .await?;
            for error in errors {
                runner.emit_error(user_extension_load_error(error));
            }
            Ok(runner)
        })
    })
}

pub fn factories(
    widget_sender: tokio::sync::mpsc::UnboundedSender<
        maho_interactive::interactive_extension_ui::UiRequest,
    >,
    parent: TaskParent,
) -> Vec<NativeAsyncExtensionFactory> {
    factories_with_mcp_registry(widget_sender, parent, McpRegistryBinding::session_owned())
}

pub fn factories_with_mcp_registry(
    widget_sender: tokio::sync::mpsc::UnboundedSender<
        maho_interactive::interactive_extension_ui::UiRequest,
    >,
    parent: TaskParent,
    mcp_registry: McpRegistryBinding,
) -> Vec<NativeAsyncExtensionFactory> {
    let fallback_parent = parent.clone();
    let help_widget_sender = widget_sender.clone();
    let history_widget_sender = widget_sender.clone();
    let file_widget_sender = widget_sender.clone();
    let file_render: maho_ext_builtin_loose::files::RenderBinding = Arc::new(move |_| {
        let sender = file_widget_sender.clone();
        Rc::new(move || {
            drop(sender.send(maho_interactive::interactive_extension_ui::UiRequest::WidgetFrame))
        })
    });
    let mcp_gate: Arc<std::sync::Mutex<Option<maho_ext_mcp::service::McpNativeToolSearchGate>>> =
        Arc::new(std::sync::Mutex::new(None));
    let tool_search_gate = mcp_gate.clone();
    let tool_search_service: Arc<
        std::sync::Mutex<Option<super::tool_search::SharedToolSearchService>>,
    > = Arc::new(std::sync::Mutex::new(None));
    let tool_search_slot = tool_search_service.clone();
    vec![
            #[cfg(windows)]
            factory("memory-report", super::memory_report_registry::MemoryReportCommand),
            factory("recommended-models", maho_ext_recommended_models::RecommendedModels),
            factory("relocate-session", maho_ext_relocate_session::RelocateSession),
            factory("permission-system", maho_ext_permission_system::PermissionSystem),
            factory("gpt-apply-patch", maho_ext_gpt_apply_patch::index::ApplyPatchExtension),
            factory("tool-search", ToolSearch { mcp_native_enabled: Arc::new(move || tool_search_gate.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref().is_some_and(|gate| gate.enabled())), service: tool_search_slot }),
            factory("todowrite", Todo(widget_sender)),
            factory("websearch", maho_ext_websearch::index::WebsearchExtension { home: maho_core::config::home_dir().into(),
                provider_native_bypass: Arc::new(|model| {
                    if maho_ext_anthropic_web_search::supports_native_anthropic_web_search(model) {
                        return maho_ext_anthropic_web_search::parse_enabled(std::env::var("PI_ANTHROPIC_WEB_SEARCH").ok().as_deref());
                    }
                    maho_ext_openai_web_search::supports_native_openai_web_search(model)
                        && maho_ext_openai_web_search::parse_enabled(std::env::var("PI_OPENAI_WEB_SEARCH").ok().as_deref())
                }),
            }),
            factory("look-at", maho_ext_look_at::index::LookAtExtension {
                runner: maho_ext_look_at::runner::create_vision_runner(Arc::new(|ctx, model, context, options| ctx.model_registry.stream_simple(model, context, Some(options))),
                    Some(Arc::new(|bytes, mime, options| Box::pin(async move {
                        let prepared = super::super::utils::image_process::process_image(&bytes, &mime,
                            super::super::utils::image_process::ProcessImageOptions { auto_resize_images: Some(options.auto_resize_images), ..Default::default() }).await.map_err(ExtensionFailure::new)?;
                        Ok(maho_ext_look_at::image_input::ProcessedImage { data: prepared.data, mime_type: prepared.mime_type, hints: prepared.hints })
                    })))),
            }),
            factory("account", maho_ext_account::Account),
            factory("service-tier", maho_ext_builtin_loose::service_tier::ServiceTierExtension {
                host: Arc::new(ServiceTierHost),
            }),
            factory("reasoning", maho_ext_reasoning::Reasoning {
                host: Arc::new(super::reasoning_host::NativeReasoningHost::new(Arc::new({
                    let parent = parent.clone();
                    move || parent.get().and_then(|parent| parent())
                }))),
            }),
            factory("import-repro", maho_ext_builtin_loose::import_repro::ImportRepro {
                session_dir: Arc::new(|ctx| ctx.session_manager.get_session_dir().ok_or_else(|| ExtensionFailure::new("Session directory is unavailable"))),
                fetch: maho_ext_builtin_loose::import_repro::github_fetch(),
            }),
            factory("diff", maho_ext_builtin_loose::diff::Diff { render_binding: file_render.clone() }),
            factory("files", maho_ext_builtin_loose::files::Files { render_binding: file_render }),
            factory("prompt-url-widget", maho_ext_builtin_loose::prompt_url_widget::PromptUrlWidget),
            factory("tps", maho_ext_builtin_loose::tps::Tps),
            factory("redraws", maho_ext_builtin_loose::redraws::Redraws { full_redraws: Arc::new(|host| host.full_redraws()) }),
            factory("gpt-account", maho_ext_builtin_loose::gpt_account::GptAccount {
                open_browser: maho_ext_builtin_loose::oauth_login_interaction::platform_open_browser(),
                login: Arc::new({
                    let parent = parent.clone();
                    move |ctx| {
                        let session = parent.get().and_then(|parent| parent());
                        Box::pin(async move {
                            let session = session.ok_or_else(|| ExtensionFailure::new("No live session"))?;
                            super::gpt_account_host::login_account(&ctx, session.model_runtime()).await
                        })
                    }
                }),
            }),
            factory("ask-user", maho_ext_ask_user::AskUser),
            factory("video-in", maho_ext_video_in::VideoIn),
            factory("anthropic-web-search", maho_ext_anthropic_web_search::AnthropicWebSearch),
            factory("openai-web-search", maho_ext_openai_web_search::OpenAiWebSearch),
            factory("imagegen", maho_ext_imagegen::ImageGen::default()),
            factory("openai-image-gen", maho_ext_openai_image_gen::OpenAiImageGen),
            factory("herdr", maho_ext_herdr::Herdr),
            factory("btw", maho_ext_btw::Btw::default()),
            factory("cache-keepalive", maho_ext_cache_keepalive::CacheKeepalive::default()),
            factory("handoff-hint", maho_ext_handoff_hint::HandoffHint {
                settings: Arc::new({
                    let parent = parent.clone();
                    move || {
                        parent.get().and_then(|parent| parent())
                            .map(|session| session.with_settings_manager(|manager| manager.get_handoff_hint_settings()))
                            .map_or(maho_ext_handoff_hint::DEFAULT_HANDOFF_HINT_SETTINGS, |resolved| maho_ext_handoff_hint::HandoffHintSettings {
                                enabled: resolved.enabled, min_context_tokens: resolved.min_context_tokens, min_saving_usd: resolved.min_saving_usd,
                            })
                    }
                }),
                ..Default::default()
            }),
            factory("help", maho_ext_help::Help { display: maho_ext_help::native_display(maho_ext_help::HelpUiBindings {
                render: {
                    let render_sender = help_widget_sender.clone();
                    Arc::new(move |_| {
                        let widget_sender = render_sender.clone();
                        Rc::new(move || drop(widget_sender.send(maho_interactive::interactive_extension_ui::UiRequest::WidgetFrame)))
                    })
                },
                rows: Arc::new(|host: &dyn maho_ext_api::ExtensionTuiHost| {
                    let dimensions = host.dimensions_reader();
                    Rc::new(move || usize::from(dimensions().1))
                }),
                theme: Arc::new(|theme| {
                    maho_interactive::theme::Theme::builtin(
                        theme.name.as_deref().unwrap_or("dark"),
                        maho_interactive::theme::detect_color_mode(),
                    ).map_err(|error| maho_ext_api::ExtensionFailure::new(error.to_string()))
                }),
            }) }),
            factory("history-search", maho_ext_history_search::HistorySearch {
                session_dir: Arc::new(|ctx| ctx.session_manager.get_session_dir().ok_or_else(|| ExtensionFailure::new("History search requires a session directory"))),
                default_sessions_root: Arc::new(|| std::path::PathBuf::from(maho_core::config::get_agent_dir()).join("sessions")),
                select: maho_ext_history_search::native_selection(maho_ext_history_search::HistoryUiBindings {
                    render: Arc::new(move |_| {
                        let widget_sender = history_widget_sender.clone();
                        Rc::new(move || drop(widget_sender.send(maho_interactive::interactive_extension_ui::UiRequest::WidgetFrame)))
                    }),
                    theme: Arc::new(|theme| {
                        maho_interactive::theme::Theme::builtin(
                            theme.name.as_deref().unwrap_or("dark"),
                            maho_interactive::theme::detect_color_mode(),
                        ).map_err(|error| maho_ext_api::ExtensionFailure::new(error.to_string()))
                    }),
                }),
            }),
            factory("model-fallback", maho_ext_model_fallback::ModelFallback { is_using_oauth: Arc::new(move |model| {
                fallback_parent.get().and_then(|parent| parent()).is_some_and(|parent| parent.model_registry().is_using_oauth(model))
            }) }),
            factory("compaction", maho_ext_compaction::CompactionExtension),
            factory("webfetch", maho_ext_webfetch::index::WebfetchExtension),
            factory("rules", maho_ext_rules::Rules),
            factory("goal", maho_ext_goal::GoalExtension::default()),
            factory("codemode", Codemode { parent: parent.clone() }),
            // RESERVED (assembly, sequential): the builtin-mcps owner's native MCP declaration is
            // added here once its source receipt lands; this is the MCP declaration seam the plan
            // marks integrator-owned. Do not integrate from a summary.
            factory("mcp", Mcp { gate: mcp_gate.clone(), tool_search: tool_search_service.clone(), session_owned: mcp_registry.session_owned, registry: mcp_registry.registry }),
        ].into_iter().map(|factory| {
            let extension: Arc<dyn Extension> = Arc::from(factory.extension);
            NativeAsyncExtensionFactory { path: factory.path, source_info: factory.source_info,
                factory: Arc::new(move |api| { extension.register(api); Box::pin(async { Ok(()) }) }) }
        }).collect()
}

#[doc(hidden)]
pub struct ServiceTierHost;
impl maho_ext_builtin_loose::service_tier::ServiceTierHost for ServiceTierHost {
    fn catalog_tier(&self, model: &maho_ext_api::Model) -> Option<maho_ext_api::ServiceTier> {
        model.service_tier.map(|tier| match tier {
            maho_ai::types::ServiceTierPreference::Auto => maho_ext_api::ServiceTier::Auto,
            maho_ai::types::ServiceTierPreference::Flex => maho_ext_api::ServiceTier::Flex,
            maho_ai::types::ServiceTierPreference::Priority => maho_ext_api::ServiceTier::Priority,
            maho_ai::types::ServiceTierPreference::Ultrafast => {
                maho_ext_api::ServiceTier::Ultrafast
            }
        })
    }
    fn upstream_id(&self, model: &maho_ext_api::Model) -> String {
        model
            .upstream_model_id
            .clone()
            .unwrap_or_else(|| model.id.clone())
    }
    fn remembered(
        &self,
        ctx: &maho_ext_api::ExtensionContext,
        model: &maho_ext_api::Model,
    ) -> Result<Option<maho_ext_api::ServiceTier>, ExtensionFailure> {
        let manager = maho_core::settings_manager::SettingsManager::create(
            &ctx.cwd.to_string_lossy(),
            &ctx.agent_dir.to_string_lossy(),
            &maho_core::config::home_dir(),
            (ctx.is_project_trusted_fn)(),
        );
        Ok(manager
            .get_model_service_tier(&model.provider, &model.id)
            .and_then(parse_service_tier))
    }
    fn global_tier(
        &self,
        ctx: &maho_ext_api::ExtensionContext,
    ) -> Result<Option<maho_ext_api::ServiceTier>, ExtensionFailure> {
        let manager = maho_core::settings_manager::SettingsManager::create(
            &ctx.cwd.to_string_lossy(),
            &ctx.agent_dir.to_string_lossy(),
            &maho_core::config::home_dir(),
            (ctx.is_project_trusted_fn)(),
        );
        Ok(manager
            .get_string("openai.serviceTier")
            .as_deref()
            .and_then(parse_service_tier))
    }
    fn persist<'a>(
        &'a self,
        ctx: &'a maho_ext_api::ExtensionContext,
        model: &'a maho_ext_api::Model,
        tier: maho_ext_api::ServiceTier,
    ) -> maho_ext_api::ExtensionFuture<'a, ()> {
        Box::pin(async move {
            let mut manager = maho_core::settings_manager::SettingsManager::create(
                &ctx.cwd.to_string_lossy(),
                &ctx.agent_dir.to_string_lossy(),
                &maho_core::config::home_dir(),
                (ctx.is_project_trusted_fn)(),
            );
            let tier = match tier {
                maho_ext_api::ServiceTier::Auto => "auto",
                maho_ext_api::ServiceTier::Flex => "flex",
                maho_ext_api::ServiceTier::Priority => "priority",
                maho_ext_api::ServiceTier::Ultrafast => "ultrafast",
            };
            manager
                .set_model_service_tier(&model.provider, &model.id, tier)
                .map_err(ExtensionFailure::new)
        })
    }
}
fn parse_service_tier(tier: &str) -> Option<maho_ext_api::ServiceTier> {
    match tier {
        "auto" => Some(maho_ext_api::ServiceTier::Auto),
        "flex" => Some(maho_ext_api::ServiceTier::Flex),
        "priority" => Some(maho_ext_api::ServiceTier::Priority),
        "ultrafast" => Some(maho_ext_api::ServiceTier::Ultrafast),
        _ => None,
    }
}

pub fn test_service_tier_host() -> impl maho_ext_builtin_loose::service_tier::ServiceTierHost {
    ServiceTierHost
}

struct RuntimeActions(maho_ext_api::ExtensionRuntime);
pub type TaskParent = Arc<
    std::sync::OnceLock<
        Arc<dyn Fn() -> Option<maho_core::agent_session::AgentSession> + Send + Sync>,
    >,
>;

/// The RESOLVED `task.isolation` block (enabled/backend/merge/apply) of the omo config, as the task
/// tool's `omoConfig.task.isolation` (omo-config-core `OmoTaskIsolationSchema`; the resolved config
/// already carries the schema defaults, so an absent key stays absent here).
struct Codemode {
    parent: TaskParent,
}
struct Images;
impl maho_codemode::tool::image_resize::EvalImageSdk for Images {
    fn resize_image<'a>(
        &'a self,
        bytes: Vec<u8>,
        mime: &'a str,
        max_bytes: Option<usize>,
    ) -> maho_codemode::tool::image_resize::ImageFuture<
        'a,
        Option<maho_codemode::tool::image_resize::ResizedImage>,
    > {
        Box::pin(async move {
            // senpi `resizeEvalImage`: `resizeImage()` returning null keeps the original image with
            // no note, and the only note is `formatDimensionNote(resized)`.
            let mut resize = super::super::utils::image_resize::ImageResizeOptions::default();
            if let Some(max_bytes) = max_bytes {
                resize.max_bytes = max_bytes as f64;
            }
            let Some(resized) =
                super::super::utils::image_resize::resize_image(&bytes, mime, resize).await
            else {
                return Ok(None);
            };
            let dimension_note = super::super::utils::image_resize::format_dimension_note(&resized)
                .unwrap_or_default();
            Ok(Some(maho_codemode::tool::image_resize::ResizedImage {
                data: resized.data,
                mime_type: resized.mime_type,
                dimension_note,
            }))
        })
    }
    fn convert_to_png<'a>(
        &'a self,
        data: &'a str,
        mime_type: &'a str,
    ) -> maho_codemode::tool::image_resize::ImageFuture<
        'a,
        Option<maho_codemode::tool::image_resize::EvalImageContent>,
    > {
        Box::pin(async move {
            Ok(
                super::super::utils::image_convert::convert_to_png(data, mime_type).map(|image| {
                    maho_codemode::tool::image_resize::EvalImageContent {
                        data: image.data,
                        mime_type: image.mime_type,
                    }
                }),
            )
        })
    }
}
impl Extension for Codemode {
    fn register(&self, api: &mut maho_ext_api::ExtensionApi) {
        let env_passthrough = self
            .parent
            .get()
            .and_then(|p| p())
            .map(|s| s.with_settings_manager(|m| m.get_bash_env_scrub_passthrough()))
            .unwrap_or_else(|| {
                maho_core::settings_manager::SettingsManager::create(
                    &api.registered.registration_cwd.to_string_lossy(),
                    &maho_core::config::get_agent_dir(),
                    &maho_core::config::home_dir(),
                    true,
                )
                .get_bash_env_scrub_passthrough()
            });
        if let Err(error) = maho_codemode::register(
            api,
            maho_codemode::CodemodeExtensionOptions {
                image_sdk: Arc::new(Images),
                complete: Arc::new(|request, context| {
                    Box::pin(super::codemode_services::complete(request, context))
                }),
                home_dir: maho_core::config::home_dir().into(),
                environment: maho_support::utf8_env(),
                js_runtime: maho_codemode::extension::runtime_info::probe_js_runtime_info(
                    &maho_support::utf8_env(),
                ),
                env_passthrough,
            },
        ) {
            std::panic::panic_any(error);
        }
    }
}
impl RuntimeActions {
    fn actions(&self) -> Result<Arc<dyn ExtensionActions>, ExtensionFailure> {
        self.0.message_actions()
    }
}
impl ExtensionActions for RuntimeActions {
    fn send_message(
        &self,
        message: maho_ext_api::CustomMessage,
        options: maho_ext_api::SendMessageOptions,
    ) -> Result<(), ExtensionFailure> {
        self.actions()?.send_message(message, options)
    }
    fn send_message_with_receipt(
        &self,
        message: maho_ext_api::CustomMessage,
        options: maho_ext_api::SendMessageOptions,
    ) -> Result<maho_ext_api::MessageDeliveryReceipt, ExtensionFailure> {
        self.actions()?.send_message_with_receipt(message, options)
    }
    fn send_user_message(
        &self,
        content: maho_ext_api::UserMessageContent,
        options: maho_ext_api::SendUserMessageOptions,
    ) -> Result<(), ExtensionFailure> {
        self.actions()?.send_user_message(content, options)
    }
    fn append_entry(
        &self,
        kind: &str,
        data: Option<maho_ext_api::JsonValue>,
    ) -> Result<(), ExtensionFailure> {
        self.actions()?.append_entry(kind, data)
    }
    fn get_all_tools(&self) -> Result<Vec<maho_ext_api::ToolInfo>, ExtensionFailure> {
        self.actions()?.get_all_tools()
    }
}
struct ToolSearch {
    mcp_native_enabled: Arc<dyn Fn() -> bool + Send + Sync>,
    service: Arc<std::sync::Mutex<Option<super::tool_search::SharedToolSearchService>>>,
}
impl Extension for ToolSearch {
    fn register(&self, api: &mut maho_ext_api::ExtensionApi) {
        // Create the ONE shared tool-search service and publish it for the MCP factory, so the
        // tool_search tool, the MCP catalog feed, the native gate and the adapter all read it.
        let service = Arc::new(tokio::sync::Mutex::new(
            maho_ext_tool_search::service::ToolSearchService::new(
                api.runtime.clone(),
                Arc::new(RuntimeActions(api.runtime.clone())),
            ),
        ));
        maho_ext_tool_search::index::ToolSearchExtension {
            actions: Arc::new(RuntimeActions(api.runtime.clone())),
            mcp_native_enabled: self.mcp_native_enabled.clone(),
        }
        .register_with_service(api, service.clone());
        *self
            .service
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(service);
    }
}
struct Mcp {
    gate: Arc<std::sync::Mutex<Option<maho_ext_mcp::service::McpNativeToolSearchGate>>>,
    tool_search: Arc<std::sync::Mutex<Option<super::tool_search::SharedToolSearchService>>>,
    /// The host's registry, or one this factory keeps for every runtime it registers (each
    /// session replacement registers the extension again).
    registry: Arc<maho_ext_mcp::host_registry::HostMcpRegistry>,
    /// No host registry was passed, so the sessions of this factory own `registry`.
    session_owned: bool,
}
/// Upstream `shouldDisposeMcpService`: only a quit or a reload ends the factory-owned registry.
fn registry_ends_with(event: &maho_ext_api::ExtensionEvent) -> bool {
    matches!(
        event,
        maho_ext_api::ExtensionEvent::SessionShutdown(shutdown)
            if matches!(
                shutdown.reason,
                maho_ext_api::SessionReason::Quit | maho_ext_api::SessionReason::Reload
            )
    )
}
/// Distinct lease owner per session service on a host-shared registry (senpi passes the
/// `McpService` instance itself as the owner).
static NEXT_MCP_OWNER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
impl Extension for Mcp {
    fn register(&self, api: &mut maho_ext_api::ExtensionApi) {
        let tool_search = self
            .tool_search
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let owner = NEXT_MCP_OWNER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let registry = self.registry.clone();
        let extension = maho_ext_mcp::index::McpExtension {
            registry: registry.clone(),
            owner,
            tool_search,
        };
        let service = extension.register_with_service(api);
        // A host-shared registry outlives every session: the service's own shutdown detaches this
        // owner's leases. The factory's own registry is torn down when its sessions end (quit) or the
        // runtime reloads, as upstream `shouldDisposeMcpService` disposes its service. A new, resumed
        // or forked session re-attaches to the connections the replaced one released, as upstream's
        // process-wide service keeps them, instead of closing and reconnecting every server.
        if self.session_owned {
            api.on(
                maho_ext_api::EventKind::SessionShutdown,
                Arc::new(move |event, _| {
                    let registry = registry.clone();
                    let dispose = registry_ends_with(event);
                    Box::pin(async move {
                        if dispose {
                            registry.dispose().await.map_err(|error| {
                                maho_ext_api::ExtensionFailure::new(error.to_string())
                            })?;
                        }
                        Ok(maho_ext_api::EventResult::None)
                    })
                }),
            );
        }
        if let Ok(service) = service.try_lock() {
            *self
                .gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(service.native_tool_search_gate());
        }
    }
}
struct Todo(
    tokio::sync::mpsc::UnboundedSender<maho_interactive::interactive_extension_ui::UiRequest>,
);
impl Extension for Todo {
    fn register(&self, api: &mut maho_ext_api::ExtensionApi) {
        let ui_requests = self.0.clone();
        maho_ext_todotools::index::NativeTodotoolsExtension {
            actions: Arc::new(RuntimeActions(api.runtime.clone())),
            widget_sender: self.0.clone(),
            copy_markdown: Arc::new(move |text| {
                let ui_requests = ui_requests.clone();
                Box::pin(async move {
                    super::super::utils::clipboard::copy_text(&text)
                        .await
                        .map(|copy| {
                            maho_interactive::interactive_extension_ui::hand_copy_to_terminal(
                                &copy,
                                |request| ui_requests.send(request).is_ok(),
                            )
                        })
                        .map_err(ExtensionFailure::new)
                })
            }),
        }
        .register(api);
    }
}

#[cfg(test)]
mod mcp_registry_tests {
    use maho_ext_api::{ExtensionEvent, SessionReason, SessionShutdownEvent};
    use maho_ext_mcp::{
        config_schema::McpServerConfig, connection::ServerConnection, log::McpLogger,
    };
    use std::sync::{Arc, Mutex};

    fn shutdown(reason: SessionReason) -> ExtensionEvent {
        ExtensionEvent::SessionShutdown(SessionShutdownEvent {
            reason,
            target_session_file: None,
            signal: None,
        })
    }

    /// Upstream keeps its process-wide MCP service across a new, resumed or forked session and
    /// disposes it only on quit or reload. Every runtime a session replacement rebuilds through the
    /// reloading factory leases from the one registry the factory was given, and quit disposes it.
    #[tokio::test]
    async fn session_replacements_keep_one_registry_that_quit_disposes() {
        let root = tempfile::tempdir().expect("project dir");
        let cwd = root.path().to_string_lossy().into_owned();
        let agent_dir = root.path().join("agent").to_string_lossy().into_owned();
        let binding = super::McpRegistryBinding::session_owned();
        binding.registry.attach(
            "key",
            u64::MAX,
            || {
                ServerConnection::new(
                    "server",
                    McpServerConfig::default(),
                    None,
                    Arc::new(Mutex::new(
                        McpLogger::new("server", root.path(), None).expect("logger"),
                    )),
                )
            },
            false,
        );
        let (widget_sender, _widget_requests) = tokio::sync::mpsc::unbounded_channel();
        let factory = super::reloading_runtime_factory(
            widget_sender,
            Arc::new(std::sync::OnceLock::new()),
            binding.clone(),
            Vec::new(),
            super::ExtensionSwitches {
                no_extensions: true,
                ..Default::default()
            },
            maho_ext_api::ExtensionSessionProfile::default(),
        );
        let context = || {
            crate::cli::project_trust::project_trust_extension_context_with(
                &cwd,
                &agent_dir,
                maho_core::project_trust::AppMode::Interactive,
                Arc::new(crate::cli::project_trust_headless::HeadlessProjectTrustUi {
                    mode: maho_core::project_trust::AppMode::Interactive,
                }),
                false,
            )
        };
        let mut runner = factory(context()).await.expect("startup runtime");
        runner.set_runtime_factory(factory.clone());
        for reason in [
            SessionReason::New,
            SessionReason::Resume,
            SessionReason::Fork,
        ] {
            runner.emit(shutdown(reason)).await.expect("shutdown");
            assert_eq!(binding.registry.size(), 1, "{reason:?} keeps the registry");
            runner = runner
                .recreate_with_context(context())
                .await
                .expect("replacement runtime");
        }
        runner
            .emit(shutdown(SessionReason::Quit))
            .await
            .expect("quit");
        assert_eq!(
            binding.registry.size(),
            0,
            "the replacement runtime's quit disposes the same registry"
        );
    }

    #[test]
    fn only_quit_and_reload_end_the_factory_registry() {
        for (reason, ends) in [
            (SessionReason::Startup, false),
            (SessionReason::New, false),
            (SessionReason::Resume, false),
            (SessionReason::Fork, false),
            (SessionReason::Quit, true),
            (SessionReason::Reload, true),
        ] {
            let event = ExtensionEvent::SessionShutdown(SessionShutdownEvent {
                reason,
                target_session_file: None,
                signal: None,
            });
            assert_eq!(super::registry_ends_with(&event), ends, "{reason:?}");
        }
    }
}

#[cfg(test)]
mod mit_tests {
    #[tokio::test]
    async fn mit_keyword_config_controls_directive_in_a_native_prompt() {
        use maho_test_support::faux::{FauxResponse, FauxScript};
        use maho_test_support::faux_session::FauxSession;
        use std::fs;

        let home = tempfile::tempdir().expect("isolated config home");
        let dir = home.path().join(".omo");
        fs::create_dir(&dir).expect("create config directory");
        let env: maho_config::Env =
            [("HOME".into(), home.path().to_string_lossy().into_owned())].into();
        for (list, expected) in [("[\"ultrawork\"]", true), ("[]", false)] {
            fs::write(
                dir.join("omo.jsonc"),
                format!(r#"{{"[native]":{{"keyword_detector":{{"enabled_expansions":{list}}}}}}}"#),
            )
            .expect("write native keyword policy");
            let result = FauxSession::new(FauxScript {
                name: "keyword-policy".into(),
                prompt: "ulw review the session export".into(),
                responses: vec![FauxResponse {
                    content: "Done.".into(),
                    stop_reason: "stop".into(),
                }],
            })
            .with_native_extension(super::mit_keyword_factory(env.clone()))
            .run_native()
            .await
            .expect("run the native keyword prompt");
            let messages = result["messages"].as_array().expect("session messages");
            assert!(
                messages
                    .iter()
                    .any(|message| message["role"] == "assistant")
            );
            assert_eq!(
                messages.iter().any(|message| {
                    message["customType"] == maho_ultrawork::DIRECTIVE_MESSAGE_TYPE
                }),
                expected,
                "allowlist {list}"
            );
        }
    }

    /// task-integration.md §11.2 tests 1-4.
    #[test]
    fn delegated_children_are_recognised_from_the_environment() {
        let env = |pairs: &[(&str, &str)]| -> maho_config::Env {
            pairs
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect()
        };
        assert!(super::delegated_child(&env(&[("MHC_TASK_DEPTH", "1")])));
        assert!(super::delegated_child(&env(&[("MHC_TASK_ID", "Fix")])));
        assert!(!super::delegated_child(&env(&[])));
        assert!(!super::delegated_child(&env(&[("MHC_TASK_DEPTH", "0")])));
        assert!(!super::delegated_child(&env(&[("MHC_TASK_ID", " ")])));
        assert!(super::delegated_child(&env(&[("SENPI_TASK_MEMBER", "")])));
        // The shared rule reads the variables the task runner actually sets.
        assert_eq!(
            maho_ultrawork::switches::TASK_ID_ENV,
            maho_task::settings::TASK_ID_ENV
        );
        assert_eq!(
            maho_ultrawork::switches::TASK_DEPTH_ENV,
            maho_task::settings::DEPTH_ENV
        );
    }

    /// task-integration.md §11.2 test 1 through a native prompt: a task child passes the keyword
    /// through without a directive.
    #[tokio::test]
    async fn delegated_child_prompt_gets_no_keyword_directive() {
        use maho_test_support::faux::{FauxResponse, FauxScript};
        use maho_test_support::faux_session::FauxSession;

        let home = tempfile::tempdir().expect("isolated config home");
        let dir = home.path().join(".omo");
        std::fs::create_dir(&dir).expect("create config directory");
        std::fs::write(
            dir.join("omo.jsonc"),
            r#"{"[native]":{"keyword_detector":{"enabled_expansions":["ultrawork"]}}}"#,
        )
        .expect("write native keyword policy");
        let env: maho_config::Env = [
            ("HOME".into(), home.path().to_string_lossy().into_owned()),
            ("MHC_TASK_DEPTH".into(), "1".into()),
        ]
        .into();
        let result = FauxSession::new(FauxScript {
            name: "delegated-keyword".into(),
            prompt: "ulw review the session export".into(),
            responses: vec![FauxResponse {
                content: "Done.".into(),
                stop_reason: "stop".into(),
            }],
        })
        .with_native_extension(super::mit_keyword_factory(env))
        .run_native()
        .await
        .expect("run the native keyword prompt");
        let messages = result["messages"].as_array().expect("session messages");
        assert!(
            !messages
                .iter()
                .any(|message| message["customType"] == maho_ultrawork::DIRECTIVE_MESSAGE_TYPE)
        );
    }

    /// task-integration.md §15.2 tests 1 and 2: the delegation factories follow the settings
    /// selection; other MIT ids stay unfiltered.
    #[test]
    fn delegation_factories_are_selectable() {
        let disabled = super::BuiltinExtensionSelection {
            enabled: None,
            disabled: vec!["task".into()],
        };
        assert!(!disabled.is_active("task"));
        assert!(disabled.is_active("workpool"));
        assert!(disabled.is_active("memory"));
        let enabled = super::BuiltinExtensionSelection {
            enabled: Some(vec!["task".into()]),
            disabled: Vec::new(),
        };
        assert!(enabled.is_active("task"));
        assert!(!enabled.is_active("workpool"));
        assert!(enabled.is_active("memory"));
        let default = super::BuiltinExtensionSelection {
            enabled: None,
            disabled: Vec::new(),
        };
        assert!(default.is_active("task") && default.is_active("workpool"));
    }

    /// Issue #36: the denylist turns the memory engine off, and an allowlist that does not name it
    /// still does not.
    #[test]
    fn the_denylist_turns_the_memory_engine_off() {
        let disabled = super::BuiltinExtensionSelection {
            enabled: None,
            disabled: vec!["memory".into()],
        };
        assert!(!disabled.is_active("memory"));
        assert!(disabled.is_active("task"));
        let both = super::BuiltinExtensionSelection {
            enabled: Some(vec!["memory".into()]),
            disabled: vec!["memory".into()],
        };
        assert!(!both.is_active("memory"));
    }

    /// Issues #36 and #38: each switch leaves out exactly its own builtins, `--no-extensions` keeps
    /// them all, and the two new switches reach the sessions this one starts.
    #[tokio::test]
    async fn the_memory_and_mcp_switches_unmount_their_builtins_and_are_inherited() {
        let (widget_sender, _widget_requests) = tokio::sync::mpsc::unbounded_channel();
        let mut all = super::factories(widget_sender, std::sync::Arc::default());
        all.extend(super::async_factories(super::mit_config_factories()));
        let memory = ["<builtin:memory>"];
        let mcp = [
            "<builtin:mcp>",
            "<builtin:mcp-builtins>",
            "<builtin:ast-grep>",
            "<builtin:git-bash>",
        ];
        let paths = |factories: &[super::NativeAsyncExtensionFactory]| {
            factories
                .iter()
                .map(|factory| factory.path.clone())
                .collect::<Vec<_>>()
        };
        let before = paths(&all);
        for path in memory.iter().chain(&mcp) {
            assert!(
                before.iter().any(|known| known == path),
                "{path} is mounted"
            );
        }
        for (switches, removed) in [
            (
                super::ExtensionSwitches {
                    no_extensions: true,
                    ..Default::default()
                },
                Vec::new(),
            ),
            (
                super::ExtensionSwitches {
                    no_memory: true,
                    ..Default::default()
                },
                memory.to_vec(),
            ),
            (
                super::ExtensionSwitches {
                    no_mcp: true,
                    ..Default::default()
                },
                mcp.to_vec(),
            ),
        ] {
            let mut kept = all.clone();
            super::apply_builtin_switches(&mut kept, switches);
            let after = paths(&kept);
            let gone: Vec<_> = before
                .iter()
                .map(String::as_str)
                .filter(|path| !after.iter().any(|kept| kept == path))
                .collect();
            let mut removed = removed;
            removed.sort_unstable_by_key(|path| before.iter().position(|known| known == path));
            assert_eq!(gone, removed, "{switches:?}");
            // Only the factory the switches added is loaded: it hands them on.
            let added: Vec<_> = kept
                .into_iter()
                .filter(|factory| !before.contains(&factory.path))
                .collect();
            let loaded = maho_ext_host::loader::load_extensions_async(
                added,
                std::path::Path::new("."),
                Default::default(),
            )
            .await;
            let inherited = maho_ext_api::ChildPermissions::read(&loaded.runtime).expect("live");
            assert_eq!(
                (inherited.no_memory, inherited.no_mcp),
                (switches.no_memory, switches.no_mcp)
            );
        }
    }

    struct Saved(std::path::PathBuf);
    impl maho_ext_api::ToolSessionManager for Saved {
        fn session_id(&self) -> &str {
            "saved"
        }
        fn session_file(&self) -> Option<&std::path::Path> {
            Some(&self.0)
        }
    }
    impl maho_ext_api::SessionManager for Saved {
        fn get_entries(&self) -> Vec<maho_ext_api::SessionEntry> {
            Vec::new()
        }
        fn get_branch(&self) -> Vec<maho_ext_api::SessionEntry> {
            Vec::new()
        }
        fn get_leaf_id(&self) -> Option<String> {
            None
        }
        fn get_session_name(&self) -> Option<String> {
            None
        }
    }

    /// What a session starts gets `--no-memory-lanes` when the session is not saved or was itself
    /// started with it (a grandchild), and not from a saved session.
    #[tokio::test]
    async fn the_children_of_an_unsaved_session_start_no_memory_lane() {
        use maho_core::project_trust::AppMode::Print;
        for (saved, inherited, expected) in [
            (true, false, false),
            (false, false, true),
            (true, true, true),
        ] {
            let mut factories = Vec::new();
            super::apply_builtin_switches(
                &mut factories,
                super::ExtensionSwitches {
                    no_memory_lanes: inherited,
                    ..Default::default()
                },
            );
            let mut context = crate::cli::project_trust::project_trust_extension_context_with(
                ".",
                ".",
                Print,
                std::sync::Arc::new(crate::cli::project_trust_headless::HeadlessProjectTrustUi {
                    mode: Print,
                }),
                false,
            );
            if saved {
                context.session_manager = std::sync::Arc::new(Saved("/s/a.jsonl".into()));
            }
            let mut runner = maho_ext_host::runner::ExtensionRunner::from_async_factories(
                factories,
                context,
                maho_ext_api::ExtensionSessionProfile::default(),
            )
            .await
            .expect("runner");
            runner
                .emit(maho_ext_api::ExtensionEvent::SessionStart(
                    maho_ext_api::SessionStartEvent {
                        sizes_only: false,
                        reason: maho_ext_api::SessionReason::Startup,
                        initial_model_provenance: None,
                        previous_session_file: None,
                        attended: None,
                    },
                ))
                .await
                .expect("session start");
            let args = maho_ext_api::ChildPermissions::read(&runner.runtime)
                .expect("live")
                .args();
            assert_eq!(
                args.iter().any(|arg| arg == "--no-memory-lanes"),
                expected,
                "saved {saved}, inherited {inherited}"
            );
        }
    }

    #[test]
    fn mit_profile_mounts_the_mit_extensions_in_order() {
        let paths: Vec<String> = super::mit_config_factories()
            .into_iter()
            .map(|factory| factory.path)
            .collect();
        assert_eq!(
            paths,
            [
                "<builtin:legacy-switches>",
                "<builtin:config-notices>",
                "<builtin:config-hot-reload>",
                "<builtin:model-profile>",
                "<builtin:format>",
                "<builtin:lsp>",
                "<builtin:task>",
                "<builtin:workpool>",
                "<builtin:agy-tools>",
                "<builtin:memory>",
                "<builtin:brand-badge>",
                "<builtin:browser>",
                "<builtin:telemetry>",
                "<builtin:git>",
                "<builtin:skills>",
                "<builtin:claude-compat>",
                "<builtin:skill-pointers>",
                "<builtin:ultrawork>",
                "<builtin:mcp-builtins>",
                "<builtin:git-bash>",
                "<builtin:ast-grep>",
                "<builtin:gateway>",
                "<builtin:context-files>",
                "<builtin:approval-gates>",
                "<builtin:side-panel>",
                "<builtin:feedback>",
                "<builtin:x-search>",
                "<builtin:eni>",
                "<builtin:comment-checker>",
                "<builtin:onboarding>",
                "<builtin:app-toolkits>",
                "<builtin:ulw-loop>",
                "<builtin:ulw-execute-continuation>",
                "<builtin:claim-receipt>",
                "<builtin:fallback-architect>"
            ]
        );
    }
}
