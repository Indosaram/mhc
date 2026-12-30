use super::{
    args::Args,
    quit_signals::{Quit, QuitSignals},
    startup,
};
use maho_core::{project_trust::AppMode, session_manager::SessionManager};
use std::{io::IsTerminal, sync::Arc};

/// Grace on top of the configured `sessionShutdownQuitBudgetMs` for the teardown waits that run
/// outside the handler budget: a blocking memory settle, a tool child that never acks its shutdown.
/// The TUI has already stopped and the resume hint is the last output, so nothing may keep the shell
/// waiting past budget + grace.
const QUIT_TEARDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// Runs the quit teardown under `cap`, returning whether it finished. A teardown that overruns is
/// abandoned: the terminal is already restored and the resume hint already printed.
async fn run_bounded_quit_cleanup_within<F: std::future::Future>(
    cap: std::time::Duration,
    work: F,
) -> bool {
    tokio::time::timeout(cap, work).await.is_ok()
}

/// Auth problems for a run's diagnostics (senpi `collectAuthDiagnostics`). Each credential notice
/// appears once per process; with `persist_seen` it is also recorded as seen, so later runs stay quiet
/// until the problem changes (senpi#3486).
pub fn collect_auth_diagnostics(
    storage: &maho_core::auth_storage::AuthStorage,
    context: &str,
    persist_seen: bool,
) -> Vec<String> {
    let mut messages = storage.drain_errors();
    messages.extend(
        storage
            .take_pending_notices(persist_seen)
            .into_iter()
            .map(|notice| notice.message),
    );
    messages
        .into_iter()
        .map(|message| format!("({context}, auth storage) {message}"))
        .collect()
}

/// The TUI shows auth problems at startup; returns the messages and the ids to pass to
/// `AuthStorage::mark_notices_seen` once shown (senpi `interactiveAuthNotices`).
pub fn interactive_auth_notices(
    storage: &maho_core::auth_storage::AuthStorage,
) -> (Vec<String>, Vec<String>) {
    let pending = storage.take_pending_notices(false);
    let mut messages = storage.drain_errors();
    messages.extend(pending.iter().map(|notice| notice.message.clone()));
    (
        messages,
        pending.into_iter().map(|notice| notice.id).collect(),
    )
}

/// senpi main.ts `startSubscriptionUsagePolling({ agentDir, report })`: limits are known before the first
/// turn. Must run inside a tokio runtime; `report` receives a pass that failed as a whole.
pub fn start_usage_polling(agent_dir: &str, report: Arc<dyn Fn(String) + Send + Sync>) {
    use maho_core::subscription_limits::{
        limit_store::subscription_limits,
        usage_accounts::{AccountSources, list_poll_accounts},
        usage_poller::{UsagePollingOptions, start_subscription_usage_polling},
    };
    let store = super::credentials::AuthStorageCredentialStore::create(
        &std::path::Path::new(agent_dir)
            .join("auth.json")
            .to_string_lossy(),
    )
    .into_shared();
    let sources = AccountSources {
        store,
        env: Arc::new(|name| std::env::var(name).ok()),
        now: Arc::new(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_millis() as i64)
        }),
        agent_dir: Some(std::path::PathBuf::from(agent_dir)),
    };
    let _ = start_subscription_usage_polling(UsagePollingOptions {
        agent_dir: std::path::PathBuf::from(agent_dir),
        report,
        report_limits: Arc::new(|provider, account, outcome| {
            subscription_limits().report(provider, account, outcome)
        }),
        list_accounts: Arc::new(move || {
            let sources = sources.clone();
            Box::pin(async move { list_poll_accounts(&sources).await })
        }),
    });
}

/// Runs a session. `input_end` is what the end of the standard input means to an RPC session.
pub async fn run(mut parsed: Args, input_end: maho_rpc::rpc_mode::InputEnd) -> Result<(), String> {
    super::setup::register_builtin_apis();
    let stdin_tty = std::io::stdin().is_terminal();
    let mode = startup::resolve_app_mode(&parsed, stdin_tty, std::io::stdout().is_terminal());
    let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
    let cwd_text = cwd.to_string_lossy();
    let agent_dir = maho_core::config::get_agent_dir();
    if mode != AppMode::Interactive {
        super::stdout_guard::take_over_stdout();
        // senpi main.ts:1008-1012: route process-wide stdout writes (`maho_write_stdout`) to stderr
        // so stray output cannot corrupt the JSON/RPC stream.
        maho_core::output_guard::take_over_stdout();
    }
    struct InteractiveStderr;
    impl Drop for InteractiveStderr {
        fn drop(&mut self) {
            maho_interactive::interactive_stderr_guard::restore_interactive_stderr();
        }
    }
    // senpi takes stderr over only right before `ui.start()` (interactive_entry), so startup
    // diagnostics such as an unresolved `--provider/--model` stay visible on the terminal.
    let _interactive_stderr = if mode == AppMode::Interactive {
        Some(InteractiveStderr)
    } else {
        None
    };
    let stdout_is_tty = std::io::stdout().is_terminal();
    let mut indicator = super::startup_loading_indicator::StartupLoadingIndicator::new(
        super::startup_loading_indicator::StartupLoadingIndicatorOptions::new(
            |text| {
                use std::io::Write;
                if let Err(error) = std::io::stdout().lock().write_all(text.as_bytes()) {
                    maho_core::output_guard::maho_write_stderr(&format!("{error}\n"));
                }
            },
            stdout_is_tty,
        ),
    );
    if super::startup_loading_indicator::should_show_startup_loading_indicator(
        mode,
        stdout_is_tty,
        parsed.help,
    ) {
        indicator.start();
        indicator.set_phase(Some("loading settings".into()));
    }
    let facts_bootstrap = std::env::var_os("MAHO_FACTS_READ_ONLY_BOOTSTRAP").is_some()
        && maho_core::lockfile_policy::facts_lock_broker_enabled();
    if facts_bootstrap && !parsed.no_session {
        return Err("facts read-only bootstrap requires --no-session".into());
    }
    let migrations = if facts_bootstrap {
        crate::migrations::MigrationResult {
            migrated_auth_providers: vec![],
            deprecation_warnings: vec![],
        }
    } else {
        indicator
            .during_surface_write(|| {
                crate::migrations::run_migrations_with_lock(
                    &cwd,
                    std::path::Path::new(&maho_core::config::home_dir()),
                    std::path::Path::new(&agent_dir),
                    true,
                )
            })
            .map_err(|error| error.to_string())?
    };
    maho_core::timings::time("runMigrations", maho_core::timings::TimingLabel::Main);
    // senpi main.ts:1032-1034: the startup-cwd settings manager reports its diagnostics once, then is
    // used only for the sessionDir lookup and the startup selectors during session selection.
    let mut startup_settings = maho_core::settings_manager::SettingsManager::create(
        &cwd_text,
        &agent_dir,
        &maho_core::config::home_dir(),
        true,
    );
    indicator.during_surface_write(|| report_startup_settings_diagnostics(&startup_settings));
    // senpi main.ts:1320-1331: the experimental first-time setup (theme choice and analytics
    // opt-in) runs before any runtime service is created, so the chosen settings apply everywhere.
    if mode == AppMode::Interactive
        && !parsed.help
        && parsed.list_models.is_none()
        && !parsed.list_tips
        && super::startup_ui::should_run_first_time_setup()
    {
        indicator.during_surface_write(|| {
            super::startup_ui::show_first_time_setup(&mut startup_settings)
        })?;
        maho_core::timings::time("firstTimeSetup", maho_core::timings::TimingLabel::Main);
    }
    if mode == AppMode::Rpc && parsed.multi_session {
        // senpi main.ts:1112-1154: a multi-session RPC host serves every session in this process,
        // built from the CLI configuration, instead of the single-session command stream. Like
        // upstream it starts only after the stdout takeover and the migrations above, and never
        // returns until its watchdog or empty-exit policy ends it.
        let mut config = super::host_runtime::CliRuntimeConfiguration::from_parsed(
            &parsed,
            &cwd_text,
            &agent_dir,
            AppMode::Rpc,
        );
        config.session_dir = resolve_session_dir(
            parsed.session_dir.as_deref(),
            std::env::var(maho_core::config::env_session_dir_var())
                .ok()
                .as_deref(),
            None,
        );
        let listen = super::host_runtime::host_listen_address(&parsed, &agent_dir);
        let core = super::host_runtime::create_configured_host_core(
            &parsed,
            config,
            &cwd_text,
            listen.as_deref(),
        )?;
        // senpi main.ts:1361-1363: the host polls subscription limits too, unless offline.
        if !(parsed.offline
            || super::shared_host::is_truthy_env_flag(
                maho_core::brand::env_value("OFFLINE", &maho_core::config::current_env())
                    .as_deref(),
            ))
        {
            start_usage_polling(
                &agent_dir,
                Arc::new(|message| {
                    maho_core::output_guard::maho_write_stderr(&format!("{message}\n"));
                }),
            );
        }
        maho_core::timings::print_timings();
        return super::host_runtime::serve_multi_session_host(core, listen)
            .await
            .map_err(|error| error.to_string());
    }
    // senpi main.ts:1157-1161: decide the final runtime cwd before creating cwd-bound runtime
    // services. --session and --resume may select a session from another project, so project
    // trust, settings, resources and models resolve against the target session cwd.
    // senpi v2026.10.27-2 `createSessionManager`: ancestry applies to fresh sessions only.
    if let Some(warning) = super::args::spawned_by_ignored_warning(&parsed) {
        indicator.during_surface_write(|| eprintln!("\x1b[33mWarning: {warning}\x1b[39m"));
    }
    let identity = Some(maho_core::session_manager::NewSessionOptions {
        id: parsed.session_id.clone(),
        spawned_by: parsed.spawned_by.clone(),
        ..Default::default()
    });
    let session_dir = resolve_session_dir(
        parsed.session_dir.as_deref(),
        std::env::var(maho_core::config::env_session_dir_var())
            .ok()
            .as_deref(),
        startup_settings.get_string("sessionDir").as_deref(),
    );
    let mut manager = if parsed.no_session {
        SessionManager::in_memory(&cwd_text, identity, None)
    } else if let Some(source) = &parsed.fork {
        fork_session(
            source,
            &cwd_text,
            session_dir.as_deref(),
            parsed.session_id.as_deref(),
        )?
    } else if let Some(argument) = &parsed.session {
        // senpi main.ts:477-513: a path opens as-is, an id/prefix resolves locally then globally.
        match resolve_session_path(argument, &cwd_text, session_dir.as_deref()) {
            ResolvedSession::Path(path) | ResolvedSession::Local(path) => {
                open_session_or_exit(
                    &path,
                    mode,
                    session_dir.as_deref(),
                    &mut indicator,
                    &parsed,
                    &cwd,
                    startup_settings.get_image_auto_resize(),
                )
                .await
            }
            ResolvedSession::Global {
                path,
                cwd: session_cwd,
            } => {
                if mode != AppMode::Interactive {
                    return Err(format!(
                        "Session found in different project: {session_cwd}\nCannot confirm forking without an interactive session. Use --fork '{argument}' to fork it into the current directory, or re-run interactively from {session_cwd}."
                    ));
                }
                let fork = indicator.during_surface_write(|| {
                    println!("\x1b[33mSession found in different project: {session_cwd}\x1b[39m");
                    prompt_confirm("Fork this session into current directory?")
                });
                if !fork {
                    indicator.stop();
                    println!("\x1b[2mAborted.\x1b[22m");
                    std::process::exit(0);
                }
                fork_session(&path, &cwd_text, session_dir.as_deref(), None)?
            }
            ResolvedSession::NotFound(argument) => {
                return Err(format!("No session found matching '{argument}'"));
            }
        }
    } else if parsed.resume {
        match indicator.during_surface_write(|| {
            super::session_picker::select_session(
                &cwd_text,
                session_dir.as_deref(),
                &startup_settings,
            )
        })? {
            Some(path) => {
                open_session_or_exit(
                    &path,
                    mode,
                    session_dir.as_deref(),
                    &mut indicator,
                    &parsed,
                    &cwd,
                    startup_settings.get_image_auto_resize(),
                )
                .await
            }
            None => {
                indicator.stop();
                println!("\x1b[2mNo session selected\x1b[22m");
                std::process::exit(0);
            }
        }
    } else if parsed.continue_session {
        let recent_path = SessionManager::recent_session_file(&cwd_text, session_dir.as_deref());
        let mut recent = match recent_path {
            Some(path) if std::path::Path::new(&path).exists() => {
                admit_or_exit(
                    &path,
                    mode,
                    true,
                    &mut indicator,
                    &parsed,
                    &cwd,
                    startup_settings.get_image_auto_resize(),
                )
                .await;
                SessionManager::continue_recent_file(&cwd_text, session_dir.as_deref(), &path)?
            }
            _ => SessionManager::create(&cwd_text, session_dir.as_deref(), None),
        };
        if session_dir.is_none()
            && recent
                .session_file()
                .is_some_and(|file| std::path::Path::new(file).exists())
        {
            recent.adopt_home_session_dir().await;
        }
        recent
    } else if let Some(id) = parsed.session_id.as_deref() {
        // senpi main.ts:537-547: an existing exact-id project session is resumed, not duplicated.
        match find_local_session_by_exact_id(id, &cwd_text, session_dir.as_deref()) {
            Some(path) => {
                if parsed.spawned_by.is_some() {
                    indicator.during_surface_write(|| {
                        eprintln!("\x1b[33mWarning: --spawned-by is ignored when resuming an existing session.\x1b[39m")
                    });
                }
                open_session_or_exit(
                    &path,
                    mode,
                    session_dir.as_deref(),
                    &mut indicator,
                    &parsed,
                    &cwd,
                    startup_settings.get_image_auto_resize(),
                )
                .await
            }
            None => {
                // UX divergence from senpi main.ts:768 (docs/divergences.md
                // TASK-SESSION-ID-WARNING): a delegated child's id comes from its orchestrator (the
                // task runner gives every run a fresh `--session-id`), so a new session is what it
                // expects and the warning would only land in the task's output.
                let warning = missing_session_warning(id, |name| std::env::var(name).ok());
                if let Some(warning) = warning {
                    indicator.during_surface_write(|| eprintln!("{warning}"));
                }
                SessionManager::create(&cwd_text, session_dir.as_deref(), identity)
            }
        }
    } else {
        SessionManager::create(&cwd_text, session_dir.as_deref(), identity)
    };
    // senpi main.ts:1168-1180: a resumed session whose stored cwd is gone continues in the launch
    // cwd after an interactive confirmation, and is an error in every other mode.
    if let Some(issue) = maho_core::session_cwd::get_missing_session_cwd_issue(&manager, &cwd_text)
    {
        if mode != AppMode::Interactive {
            return Err(maho_core::session_cwd::format_missing_session_cwd_error(
                &issue,
            ));
        }
        let options = vec!["Continue".to_owned(), "Cancel".to_owned()];
        let (theme, hardware_cursor, clear_on_shrink) = (
            startup_settings.get_string("theme"),
            startup_settings.get_show_hardware_cursor(),
            startup_settings.get_clear_on_shrink(),
        );
        let prompt = maho_core::session_cwd::format_missing_session_cwd_prompt(&issue);
        let choice = indicator.during_surface_write(|| {
            super::startup_ui::show_startup_selector(
                theme.as_deref(),
                hardware_cursor,
                clear_on_shrink,
                &prompt,
                &options,
            )
        })?;
        let session_file = issue
            .session_file
            .clone()
            .filter(|_| choice.as_deref() == Some("Continue"));
        let Some(session_file) = session_file else {
            indicator.stop();
            std::process::exit(0);
        };
        manager = reopen_in_cwd(
            manager,
            &session_file,
            session_dir.as_deref(),
            &issue.fallback_cwd,
        )
        .await?;
    }
    let session_cwd = manager.cwd().to_owned();
    // senpi `createCliRuntimeFactory`: resolve project trust for the session cwd (override, saved
    // `trust.json`, `defaultProjectTrust`, then the interactive startup prompt) before project
    // settings and resources load.
    let trust_config = super::host_runtime::CliRuntimeConfiguration::from_parsed(
        &parsed, &cwd_text, &agent_dir, mode,
    );
    let trust_mode = trust_config.trust_prompt_mode();
    let startup_ui = {
        // PERF-DIVERGENCE(packages/coding-agent/src/main.ts): upstream loads an untrusted settings
        // manager from disk again; the startup manager's global settings (already loaded after the
        // migrations) seed an in-memory one, which likewise excludes project settings.
        let bootstrap = maho_core::settings_manager::SettingsManager::in_memory(
            startup_settings.get_global().clone(),
            false,
        );
        (
            bootstrap.get_string("theme"),
            bootstrap.get_show_hardware_cursor(),
            bootstrap.get_clear_on_shrink(),
        )
    };
    let selector: Box<super::project_trust::Selector> =
        Box::new(move |title: &str, options: &[String]| {
            match super::startup_ui::show_startup_selector(
                startup_ui.0.as_deref(),
                startup_ui.1,
                startup_ui.2,
                title,
                options,
            ) {
                Ok(selected) => selected,
                Err(error) => {
                    maho_core::output_guard::maho_write_stderr(&format!("{error}\n"));
                    None
                }
            }
        });
    // senpi main.ts `createServices`: a `--permission-preset full-access` (or global `permissionPreset`)
    // session trusts its project without asking, and leaving Full access withdraws it (senpi#3414).
    let launch_trust = indicator
        .during_prompt(super::host_runtime::resolve_launch_project_trust(
            &trust_config,
            &session_cwd,
            trust_mode,
            trust_mode == AppMode::Interactive,
            selector,
            None,
        ))
        .await;
    let mut settings = launch_trust.settings_manager(&session_cwd, &agent_dir);
    settings.set_project_trust_locked(parsed.project_trust_override.is_some());
    let project_trust_warnings = launch_trust.warnings;
    // senpi main.ts:769-775 `projectTrustDiagnostics`, then `reportDiagnostics(collectSettingsDiagnosticsWithContext(..., "runtime creation"))`.
    let mut runtime_diagnostics: Vec<_> = project_trust_warnings
        .into_iter()
        .map(maho_core::settings_diagnostics::AgentSessionRuntimeDiagnostic::warning)
        .collect();
    runtime_diagnostics.extend(
        maho_core::settings_diagnostics::collect_settings_diagnostics_with_context(
            &settings,
            "runtime creation",
        ),
    );
    // Opt-in retention: only the default sessions root is pruned, never a custom --session-dir.
    // Validate synchronously so invalid settings emit startup diagnostics, then offload the
    // directory walk to a blocking worker and still surface operational failures via runtime
    // diagnostics or the live warning channel.
    let mut retention_task = if session_dir.is_none() {
        let root = std::path::PathBuf::from(maho_core::config::get_agent_dir()).join("sessions");
        match spawn_startup_retention_prune(
            settings.get_number("sessionRetentionDays"),
            manager.session_file(),
            root,
        ) {
            Ok(task) => task,
            Err(warning) => {
                runtime_diagnostics.push(
                    maho_core::settings_diagnostics::AgentSessionRuntimeDiagnostic::warning(
                        warning,
                    ),
                );
                None
            }
        }
    } else {
        None
    };
    if let Some(warning) = manager.retention_lock_error() {
        runtime_diagnostics
            .push(maho_core::settings_diagnostics::AgentSessionRuntimeDiagnostic::warning(warning));
    }
    // senpi main.ts:1254: re-apply the global `httpProxy` from the session settings (post-migration).
    // `apply` only writes keys that changed, and the bootstrap pass already set an unchanged proxy.
    {
        let current = maho_core::config::current_env();
        let mut next = current.clone();
        let proxy = settings
            .get_global()
            .get("httpProxy")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        maho_core::http_dispatcher::apply_http_proxy_settings(
            proxy.as_deref(),
            parsed.multi_session,
            &mut next,
        )?;
        maho_process_env::apply(&current, &next);
    }
    // senpi `ModelRuntime.create`: restores the stored dynamic catalogs (offline) before use.
    // PERF-DIVERGENCE(packages/coding-agent/src/main.ts): upstream also refreshes at create; nothing
    // reads the catalogs or availability before the offline refresh that follows the extension
    // provider registration below, which reloads the same state, so only that refresh runs.
    let models = maho_core::model_runtime::ModelRuntime::create(
        maho_core::model_runtime::CreateModelRuntimeOptions {
            models_path: Some(std::path::Path::new(&agent_dir).join("models.json")),
            auth_path: Some(std::path::Path::new(&agent_dir).join("auth.json")),
            agent_dir: Some(std::path::PathBuf::from(&agent_dir)),
            refresh_on_create: Some(false),
            ..Default::default()
        },
    )
    .await
    .map_err(|error| error.to_string())?;
    let has_context_messages = manager.has_context_messages();
    // senpi main.ts:1181-1188: a blank `--name` is rejected before the runtime is built.
    let session_name = match parsed.name.as_deref() {
        Some(raw) => Some(
            super::args::normalize_session_name(raw)
                .ok_or("Error: --name requires a non-empty value")?
                .to_owned(),
        ),
        None => None,
    };
    maho_core::timings::time(
        "createSessionManager",
        maho_core::timings::TimingLabel::Main,
    );
    let (widget_sender, widget_requests) = tokio::sync::mpsc::unbounded_channel();
    let reload_widget_sender = widget_sender.clone();
    let task_parent = Arc::new(std::sync::OnceLock::new());
    // One MCP registry for this process: the startup runtime and every runtime a session
    // replacement or reload rebuilds lease from it, and only a quit or a reload disposes it.
    let mcp_registry = super::default_extensions::McpRegistryBinding::session_owned();
    // Builtins with the OAuth provider lanes, filtered by the builtin-extension settings selection.
    let base_factories = indicator.during_surface_write(|| {
        super::default_extensions::assembled_factories_with_mcp_registry(
            widget_sender,
            task_parent.clone(),
            mcp_registry.clone(),
            &settings,
            std::path::Path::new(&session_cwd),
            &agent_dir,
        )
    });
    // senpi `collectExtensionLoadDiagnostics` (main.ts:129-136): an extension that cannot load is a
    // warning; startup continues without it. `--no-extensions` keeps only the `-e` paths.
    let (base_factories, extension_errors) = super::default_extensions::with_user_extensions(
        base_factories,
        &mut settings,
        &session_cwd,
        &agent_dir,
        &trust_config.resolved_extension_paths(),
        parsed.extension_switches(),
    )
    .await?;
    maho_core::timings::time(
        "discoverUserExtensions",
        maho_core::timings::TimingLabel::Main,
    );
    runtime_diagnostics.extend(extension_errors.into_iter().map(|error| {
        maho_core::settings_diagnostics::AgentSessionRuntimeDiagnostic::warning(
            super::default_extensions::extension_load_failure_message(&error.path, &error.message),
        )
    }));
    let session_profile = super::shared_host::session_profile(mode, &settings, None, None);
    let reload_session_profile = session_profile.clone();
    let mut extensions = indicator
        .during_prompt(maho_ext_host::loader::load_extensions_async(
            base_factories.clone(),
            std::path::Path::new(&session_cwd),
            session_profile.clone(),
        ))
        .await;
    super::extension_registry::mark_hidden_inline_extensions(&mut extensions.extensions);
    maho_core::timings::time("loadExtensions", maho_core::timings::TimingLabel::Main);
    let extension_snapshot = extensions.extensions.clone();
    // senpi main.ts:1262-1268: every full launch refreshes what `--help` reads.
    super::help_flags_cache::write_help_flags_cache(
        &super::help_fast_path::help_flags_scope(
            &parsed,
            &cwd,
            std::path::Path::new(&agent_dir),
            settings.is_project_trusted(),
        ),
        &extensions
            .extensions
            .iter()
            .flat_map(|extension| {
                extension
                    .flags
                    .iter()
                    .filter_map(super::help_extension_flags::help_flag_value)
            })
            .collect::<Vec<_>>(),
        &extensions
            .extensions
            .iter()
            .map(|extension| std::path::PathBuf::from(&extension.identity.resolved_path))
            .collect::<Vec<_>>(),
        env!("CARGO_PKG_VERSION"),
    );
    maho_core::timings::time("helpFlagsCache", maho_core::timings::TimingLabel::Main);
    runtime_diagnostics.extend(extensions.errors.iter().map(|error| {
        maho_core::settings_diagnostics::AgentSessionRuntimeDiagnostic::warning(format!(
            "Failed to load extension \"{}\": {}",
            error.extension_path, error.error
        ))
    }));
    if retention_task
        .as_ref()
        .is_some_and(tokio::task::JoinHandle::is_finished)
        && let Some(task) = retention_task.take()
        && let Ok(Some(warning)) = task.await
    {
        runtime_diagnostics
            .push(maho_core::settings_diagnostics::AgentSessionRuntimeDiagnostic::warning(warning));
    }
    if mode != AppMode::Interactive {
        runtime_diagnostics.extend(
            collect_auth_diagnostics(
                &models.credentials,
                "runtime creation",
                mode != AppMode::Rpc,
            )
            .into_iter()
            .map(maho_core::settings_diagnostics::AgentSessionRuntimeDiagnostic::warning),
        );
    }
    indicator.during_surface_write(|| {
        for diagnostic in &runtime_diagnostics {
            maho_core::output_guard::maho_write_stderr(&format!(
                "Warning: {}\n",
                diagnostic.message
            ));
        }
    });
    let extension_load_failed = runtime_diagnostics
        .iter()
        .any(|diagnostic| diagnostic.message.contains("Failed to load extension"));
    let providers = Arc::new(
        maho_core::agent_session_runtime::ExtensionModelRuntimeActions(std::sync::Mutex::new(
            models,
        )),
    );
    extensions
        .runtime
        .bind_providers(providers.clone())
        .map_err(|error| error.message)?;
    // senpi `createAgentSessionServices({ extensionFlagValues: parsed.unknownFlags })` ->
    // `applyExtensionFlagValues`: registered flags are applied; an unregistered `--flag` or a string
    // flag without a value is a runtime error diagnostic (main.ts `reportDiagnostics` then exit 1).
    let flag_diagnostics = if parsed.unknown_flags.is_empty() {
        Default::default()
    } else {
        let values = parsed
            .unknown_flags
            .iter()
            .map(|(name, value)| {
                (
                    name.clone(),
                    match value {
                        super::args::FlagValue::Boolean(value) => {
                            maho_ext_api::FlagValue::Boolean(*value)
                        }
                        super::args::FlagValue::String(value) => {
                            maho_ext_api::FlagValue::String(value.clone())
                        }
                    },
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        maho_core::agent_session_services::apply_extension_flag_values(
            Some(&extensions),
            Some(&values),
        )
    };
    let mut models = providers
        .0
        .lock()
        .map_err(|error| error.to_string())?
        .clone();
    // senpi agent-session-services.ts:218: once the extension providers are registered, an offline
    // refresh restores their stored catalogs as well.
    models
        .refresh(maho_ai::models::ModelsRefreshOptions {
            allow_network: Some(false),
            ..Default::default()
        })
        .await;
    // senpi `main.ts` `resolveModelScope` with `getModelNarrowingPatterns({ cliPatterns, legacyEnabledPatterns:
    // settings.getEnabledModels() })` (main.ts:825-828): scope patterns resolve against authenticated models.
    let enabled_models: Option<Vec<String>> = settings
        .get_value("enabledModels")
        .and_then(|value| serde_json::from_value(value.clone()).ok());
    let model_patterns = maho_core::model_resolver::get_model_narrowing_patterns(
        parsed.models.as_deref(),
        enabled_models.as_deref(),
    );
    let scope_models = if model_patterns.is_empty() {
        Vec::new()
    } else {
        models
            .get_available(None)
            .await
            .map_err(|error| error.to_string())?
    };
    let scope =
        maho_core::model_resolver::resolve_model_scope_from_models(model_patterns, &scope_models);
    // senpi model-resolver.ts `resolveModelScope`: each scope diagnostic is a `Warning: ...` line.
    indicator.during_surface_write(|| {
        for diagnostic in &scope.diagnostics {
            maho_core::output_guard::maho_write_stderr(&format!(
                "Warning: {}\n",
                diagnostic.message
            ));
        }
    });
    let mut options = startup::build_session_options(
        &parsed,
        &scope.scoped_models,
        has_context_messages,
        &models,
        &settings,
    );
    options.diagnostics.splice(
        0..0,
        flag_diagnostics
            .into_iter()
            .map(|diagnostic| super::args::Diagnostic {
                error: matches!(
                    diagnostic.kind,
                    maho_core::agent_session_services::AgentSessionRuntimeDiagnosticType::Error
                ),
                message: diagnostic.message,
            }),
    );
    // senpi `main.ts`: `--api-key` is a runtime key for the selected model's provider.
    if let Some(api_key) = &parsed.api_key {
        match &options.options.model {
            None => options.diagnostics.push(super::args::Diagnostic { error: true, message: "--api-key requires a model to be specified via --model, --provider/--model, or --models".into() }),
            Some(model) => models.set_runtime_api_key(&model.provider, api_key, Default::default()).await.map_err(|error| error.to_string())?,
        }
    }
    indicator.during_surface_write(|| {
        for diagnostic in &options.diagnostics {
            maho_core::output_guard::maho_write_stderr(&format!(
                "{}: {}\n",
                if diagnostic.error { "Error" } else { "Warning" },
                diagnostic.message
            ));
        }
    });
    if options
        .diagnostics
        .iter()
        .any(|diagnostic| diagnostic.error)
    {
        // senpi main.ts EXTENSION_LOAD_FAILURE_HINT: an error exit after an extension failed to load
        // points at the extension-free launch.
        if extension_load_failed
            || options
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.message.contains("Failed to load extension"))
        {
            maho_core::output_guard::maho_write_stderr(&format!(
                "Hint: Start without extensions using \"{} -ne\".\n",
                maho_core::config::app_command()
            ));
        }
        return Err("Invalid model selection".into());
    }
    let host_factory = maho_core::sdk::HostRuntimeFactory {
        model_registry: maho_core::model_registry::ModelRegistry::new(models.clone()),
        model_runtime: models,
        extension_factories: base_factories,
    };
    let created = host_factory
        .create(maho_core::sdk::CreateAgentSessionOptions {
            cwd: Some(session_cwd.clone()),
            agent_dir: Some(agent_dir.clone()),
            loaded_extensions: Some(extensions),
            settings_manager: Some(settings),
            session_manager: Some(manager),
            model: options.options.model,
            initial_model_provenance: options.options.initial_model_provenance.map(str::to_owned),
            tools: options.options.tools,
            exclude_tools: options.options.exclude_tools,
            no_tools: options.options.no_tools,
            thinking_selection: options.options.thinking_selection,
            system_prompt: parsed.system_prompt.clone(),
            append_system_prompt: parsed.append_system_prompt.clone(),
            scoped_models: startup::session_model_entries(options.options.scoped_models)?,
            defer_extension_start: true,
            session_profile,
            // senpi main.ts:1091 `...(toolRuntime !== undefined ? { toolRuntime } : {})`.
            tool_runtime: parsed
                .tool_runtime
                .map(super::tool_runtime::to_core_tool_runtime),
            auto_title_sessions: Some(startup::resolve_auto_title_sessions(
                mode,
                &parsed,
                has_context_messages,
                &maho_rpc::custom_capability::parse_client_capabilities(
                    maho_core::brand::env_value(
                        "RPC_CLIENT_CAPABILITIES",
                        &maho_core::config::current_env(),
                    )
                    .as_deref(),
                ),
                None,
            )),
            resource_inputs: maho_core::resource_loader::ResourceLoaderInputs {
                additional_extension_paths: trust_config.resolved_extension_paths(),
                additional_skill_paths: trust_config.resolved_skill_paths(),
                additional_prompt_template_paths: trust_config.resolved_prompt_template_paths(),
                no_skills: parsed.no_skills,
                no_prompt_templates: parsed.no_prompt_templates,
                ..Default::default()
            },
            ..Default::default()
        })
        .await?;
    maho_core::timings::time("createAgentSession", maho_core::timings::TimingLabel::Main);
    // senpi main.ts:1292-1295: print/json/rpc without a usable model exits 1 with the login help.
    let created_model = created.session.model();
    if mode != AppMode::Interactive
        && created_model.provider == "unknown"
        && created_model.id == "unknown"
    {
        return Err(maho_core::auth_guidance::format_no_models_available_message());
    }
    // senpi main.ts:1297-1301: the startup benchmark measures interactive startup only.
    let startup_benchmark = super::shared_host::is_truthy_env_flag(
        maho_core::brand::env_value("STARTUP_BENCHMARK", &maho_core::config::current_env())
            .as_deref(),
    );
    if startup_benchmark && mode != AppMode::Interactive {
        return Err("Error: PI_STARTUP_BENCHMARK only supports interactive mode".into());
    }
    let session = Arc::new(created.session);
    super::memory_report_registry::register_session(&session);
    // senpi `projectTrustContextFactory`: a /resume or RPC switch into another project decides its trust with
    // the launch's cache and resolution; the interactive mode may ask (hasUI true), the others never do.
    session.set_switch_project_trust(Some(super::host_runtime::switch_project_trust(
        &trust_config,
        mode == AppMode::Interactive,
    )));
    // senpi main.ts:1253: `setCapabilityOverrides(settingsManager.getTerminalCapabilityOverrides())`.
    maho_tui::terminal_image::set_capability_overrides(session.with_settings_manager(|settings| {
        settings.get_terminal_capability_overrides(&maho_core::config::current_env())
    }));
    let model_fallback_message = created.model_fallback_message;
    task_parent
        .set(session.weak_accessor())
        .map_err(|_| "Task parent already bound".to_owned())?;
    // senpi `reload()` -> `_resourceLoader.reload()`: /reload re-runs the extension decisions.
    session
        .set_extension_runtime_factory(super::default_extensions::reloading_runtime_factory(
            reload_widget_sender,
            task_parent.clone(),
            mcp_registry,
            trust_config.resolved_extension_paths(),
            parsed.extension_switches(),
            reload_session_profile,
        ))
        .await;
    session.set_context_files_enabled(!parsed.no_context_files);
    let runtime_config = super::host_runtime::CliRuntimeConfiguration::from_parsed(
        &parsed, &cwd_text, &agent_dir, mode,
    );
    {
        // senpi export-html resolves theme colors from the configured theme in every mode; the
        // single-session print/RPC path installs the same resolver as the shared host runtime.
        let mut theme_paths = Vec::new();
        if !parsed.no_themes {
            let session_cwd = session.cwd();
            let session_agent_dir = session.agent_dir();
            let theme_settings = maho_core::settings_manager::SettingsManager::in_memory(
                session.with_settings_manager(|settings| settings.get_global().clone()),
                false,
            );
            match maho_core::resource_loader::resolve_package_paths_memoized(
                &session_cwd,
                &session_agent_dir,
                &theme_settings,
                &[],
                false,
            )
            .await
            {
                Ok((paths, _)) => theme_paths.extend(
                    paths
                        .themes
                        .into_iter()
                        .filter(|resource| resource.enabled)
                        .map(|resource| std::path::PathBuf::from(resource.path)),
                ),
                Err(error) => {
                    maho_core::output_guard::maho_write_stderr(&format!(
                        "package themes: {error}\n"
                    ));
                }
            }
        }
        theme_paths.extend(
            runtime_config
                .resolved_theme_paths()
                .into_iter()
                .map(std::path::PathBuf::from),
        );
        super::default_extensions::configure_rpc_html_theme_with_paths(&session, theme_paths);
    }
    let hook_sources = session.with_settings_manager(|settings| {
        super::hook_sources::build_loaded_hook_sources(&runtime_config, settings)
    });
    session.set_hook_sources(Some(hook_sources));
    if parsed.no_skills
        || parsed.no_prompt_templates
        || !parsed.skills.is_empty()
        || !parsed.prompt_templates.is_empty()
    {
        let skill_diagnostics = session.loaded_skills().unwrap_or_default().diagnostics;
        let prompt_diagnostics = session.prompt_diagnostics();
        indicator.during_surface_write(|| {
            for diagnostic in skill_diagnostics.iter().chain(&prompt_diagnostics) {
                maho_core::output_guard::maho_write_stderr(&format!("{}\n", diagnostic.message));
            }
        });
    }
    if let Some(level) = options.options.thinking_level {
        session.set_session_thinking_level(level);
    }
    if let Some(name) = &session_name {
        session.set_session_name(name);
    }
    indicator.stop();
    if mode == AppMode::Interactive {
        crate::migrations::show_deprecation_warnings(&migrations.deprecation_warnings)
            .map_err(|error| error.to_string())?;
    }
    let process_lifetime = crate::process_crash_record::record_process_lifetime(
        std::path::Path::new(&agent_dir),
        match mode {
            AppMode::Interactive => "interactive",
            AppMode::Print => "print",
            AppMode::Json => "json",
            AppMode::Rpc => "rpc",
        },
        mode == AppMode::Rpc,
    );
    // senpi main.ts:1569-1576: subscription limits are known before the first turn; print runs never poll.
    if matches!(mode, AppMode::Rpc | AppMode::Interactive)
        && !(parsed.offline
            || super::shared_host::is_truthy_env_flag(
                maho_core::brand::env_value("OFFLINE", &maho_core::config::current_env())
                    .as_deref(),
            ))
    {
        // The TUI owns stderr in interactive mode.
        let report: Arc<dyn Fn(String) + Send + Sync> = if mode == AppMode::Interactive {
            Arc::new(|_| {})
        } else {
            Arc::new(|message| {
                maho_core::output_guard::maho_write_stderr(&format!("{message}\n"));
            })
        };
        start_usage_polling(&agent_dir, report);
    }
    if mode != AppMode::Interactive
        && let Some(task) = retention_task.take()
    {
        forward_non_interactive_retention_warning(task, |line| {
            maho_core::output_guard::maho_write_stderr(&line);
        });
    }
    let mut interactive_quit = None;
    let run = async {
        // `--print-prompt-sizes` is a report-and-exit flag: it composes the prompt with extensions
        // bound in sizes-only mode and prints a JSON measurement, never opening a turn. It is handled
        // before the mode branches because it must not fall into print mode's message loop or start
        // the interactive TUI, and because it must not attach MCP servers - the inventory reads the
        // config by name only.
        if parsed.print_prompt_sizes {
            let report = super::print_prompt_sizes::print_prompt_sizes(&session)
                .await
                .map_err(|error| error.to_string())?;
            // Print mode writes its payload to the real stdout on purpose, and so does this: the
            // report is the command's output, not a diagnostic. `maho_write_stdout` is the wrong
            // sink here because non-interactive startup took stdout over, and that guard redirects
            // process-wide stdout writes to stderr so stray output cannot corrupt a JSON/RPC stream.
            // Using it would print the report on stderr with an empty stdout.
            let json = serde_json::to_string_pretty(&report).map_err(|error| error.to_string())?;
            {
                use std::io::Write;
                let mut stdout = std::io::stdout().lock();
                stdout
                    .write_all(format!("{json}\n").as_bytes())
                    .map_err(|error| error.to_string())?;
                stdout.flush().map_err(|error| error.to_string())?;
            }
            return Ok(0);
        }
        match mode {
            AppMode::Rpc => {
                // senpi main.ts:1324-1332: RPC refreshes model catalogs in the background, bounded to 15 s
                // and skipped offline; interactive mode starts its own refresh after TUI startup.
                let offline = parsed.offline
                    || super::shared_host::is_truthy_env_flag(
                        maho_core::brand::env_value("OFFLINE", &maho_core::config::current_env())
                            .as_deref(),
                    );
                if !offline {
                    let mut runtime = session.model_runtime().clone();
                    tokio::spawn(async move {
                        let _ = tokio::time::timeout(
                            std::time::Duration::from_secs(15),
                            runtime.refresh(maho_ai::models::ModelsRefreshOptions::default()),
                        )
                        .await;
                    });
                }
                // The connection handler performs the first extension bind with the RPC UI context
                // (senpi `createRpcConnectionHandler` -> `rebindSession`), so extensions see `hasUI`.
                maho_core::timings::print_timings();
                let code = maho_rpc::rpc_mode::run_rpc_mode(
                    &session,
                    parsed.tool_runtime,
                    tokio::io::stdin(),
                    input_end,
                    tokio::io::stdout(),
                )
                .await
                .map_err(|error| error.to_string())?;
                // senpi `createRpcShutdown`: SIGTERM/SIGHUP (143/129) kill tracked detached children.
                #[cfg(unix)]
                if code == 143 || code == 129 {
                    crate::utils::shell::kill_tracked_detached_children();
                }
                Ok(code)
            }
            AppMode::Print | AppMode::Json => {
                // Nothing draws here. The closed queue makes a copy write to the terminal itself.
                drop(widget_requests);
                session
                    .bind_extensions(maho_core::agent_session::ExtensionBindings {
                        mode: Some(if mode == AppMode::Json {
                            maho_ext_api::ExtensionMode::Json
                        } else {
                            maho_ext_api::ExtensionMode::Print
                        }),
                        // senpi print-mode.ts:123-125.
                        on_error: Some(Arc::new(|error: &maho_ext_api::ExtensionError| {
                            maho_core::output_guard::maho_write_stderr(&format!(
                                "Extension error ({}): {}\n",
                                error.extension_path, error.error
                            ));
                        })),
                        ..Default::default()
                    })
                    .await;
                // senpi main.ts `readPipedStdin`: skip a silent pipe after the grace window when a prompt
                // argument was given, unless `-` forces the read.
                let stdin_options = super::piped_stdin_options::piped_stdin_options(&parsed);
                let mut on_skip =
                    || super::piped_stdin_options::write_skip_hint(&mut std::io::stderr());
                let stdin = crate::utils::piped_stdin::read_piped_stdin(
                    &mut tokio::io::stdin(),
                    crate::utils::piped_stdin::ReadPipedStdinOptions {
                        is_tty: stdin_tty,
                        has_prompt_argument: stdin_options.has_prompt_argument,
                        force_read: stdin_options.force_read,
                        grace: std::time::Duration::from_millis(
                            crate::utils::piped_stdin::PIPED_STDIN_GRACE_MS,
                        ),
                        is_regular_file: crate::utils::piped_stdin::stdin_is_regular_file(),
                        on_skip: Some(&mut on_skip),
                    },
                )
                .await
                .map_err(|error| error.to_string())?;
                maho_core::timings::time("readPipedStdin", maho_core::timings::TimingLabel::Main);
                let initial = startup::prepare_initial_message(
                    &mut parsed,
                    &cwd,
                    session.with_settings_manager(|settings| settings.get_image_auto_resize()),
                    stdin.as_deref(),
                )
                .await?;
                maho_core::timings::time(
                    "prepareInitialMessage",
                    maho_core::timings::TimingLabel::Main,
                );
                maho_core::timings::print_timings();
                // senpi print-mode.ts `runPrintMode`: the session header, session events (not raw agent
                // events) as JSON lines, fallback diagnostics and the text result all come from the
                // shared native print runner.
                let initial = initial
                    .initial_message
                    .map(|text| (text, initial.initial_images.unwrap_or_default()));
                maho_rpc::print_mode::run_print_session(
                    &session,
                    mode == AppMode::Json,
                    initial,
                    &parsed.messages,
                    tokio::io::stdout(),
                    tokio::io::stderr(),
                )
                .await
                .map_err(|error| error.to_string())
                .inspect(|_| {
                    // senpi main.ts:1385 `collectAuthDiagnostics(services.authStorage, "print mode")`.
                    for message in collect_auth_diagnostics(
                        &session.model_runtime().credentials,
                        "print mode",
                        true,
                    ) {
                        maho_core::output_guard::maho_write_stderr(&format!(
                            "Warning: {message}\n"
                        ));
                    }
                    // senpi main.ts:1387.
                    maho_core::output_guard::restore_stdout();
                })
            }
            AppMode::Interactive => {
                let initial = startup::prepare_initial_message(
                    &mut parsed,
                    &cwd,
                    session.with_settings_manager(|settings| settings.get_image_auto_resize()),
                    None,
                )
                .await?;
                maho_core::timings::time(
                    "prepareInitialMessage",
                    maho_core::timings::TimingLabel::Main,
                );
                if !startup_benchmark {
                    maho_core::timings::print_timings();
                }
                super::interactive_entry::run(
                    session.clone(),
                    &parsed,
                    initial,
                    extension_snapshot,
                    widget_requests,
                    migrations.migrated_auth_providers.clone(),
                    model_fallback_message.clone(),
                    startup_benchmark,
                    retention_task.take(),
                    &mut interactive_quit,
                )
                .await
                .map(|()| 0)
            }
        }
    };
    // senpi print-mode.ts:55-73 / rpc-mode.ts:150-162: SIGTERM/SIGHUP in print, json and RPC mode
    // kill tracked detached children, run `session_shutdown` and dispose, then exit 143/129. On
    // Windows the console events do.
    // RPC mode owns its SIGTERM/SIGHUP handling inside `run_rpc_mode` (connection release first) and
    // returns 143/129 as its exit code.
    let (result, signalled) = if matches!(mode, AppMode::Interactive | AppMode::Rpc) {
        (run.await, None)
    } else {
        let mut signals = QuitSignals::listen()?;
        let mut run = std::pin::pin!(run);
        tokio::select! {
            result = &mut run => (result, None),
            signal = signals.recv() => {
                // Before `run` is dropped: that kills a running command on this thread, where a slow
                // kill would stop the timers that limit the cleanup.
                let quit = Quit::new(signal);
                quit.end_tracked_children().await;
                (Ok(signal.exit_code()), Some((signal, quit)))
            }
        }
    };
    let signal = signalled.map(|(signal, _)| signal);
    let quit = signalled.map(|(_, quit)| quit).or(interactive_quit);
    // senpi `runtime.dispose({ processExit: true })`: the process exits right after, so quit-time handlers
    // share the total quit budget. That budget bounds the handlers, not the teardown waits around
    // them, so the cleanup as a whole is bounded too: the terminal is already restored and the
    // resume hint already printed, and the shell must come back.
    let quit_budget_ms = session
        .with_settings_manager(|settings| settings.get_session_shutdown_quit_budget_ms())
        .unwrap_or(maho_core::settings_manager::DEFAULT_SESSION_SHUTDOWN_QUIT_BUDGET_MS);
    let quit_cleanup_cap =
        std::time::Duration::from_millis(quit_budget_ms).saturating_add(QUIT_TEARDOWN_GRACE);
    let quit_cleanup_cap = quit.map_or(quit_cleanup_cap, |quit| quit.at_most(quit_cleanup_cap));
    let quit_cleanup = async {
        session.emit_session_shutdown_for_quit(true).await;
        session.dispose().await;
        session.when_tool_child_closed().await;
    };
    if !run_bounded_quit_cleanup_within(quit_cleanup_cap, quit_cleanup).await {
        maho_core::hidden_stdout_log::append_debug_note(&format!(
            "session quit cleanup overran {quit_cleanup_cap:?}; exiting without it"
        ));
    }
    drop(process_lifetime);
    // senpi's endpoint `process.once("exit", unregisterTuiEndpointSync)`: nothing is left registered.
    maho_interactive::session_control_lifecycle::unregister_endpoints_at_exit();
    if let Some(signal) = signal {
        std::process::exit(signal.exit_code());
    }
    if quit.is_some_and(|quit| quit.has_deadline()) {
        // The console is closing: nobody reads an error there, and the runtime's shutdown would wait
        // for blocking work longer than Windows does.
        if let Err(error) = &result {
            maho_core::hidden_stdout_log::append_debug_note(&format!(
                "the session ended with an error while the console closed: {error}"
            ));
        }
        std::process::exit(i32::from(result.is_err()));
    }
    let exit_code = result?;
    if exit_code != 0 {
        std::process::exit(exit_code);
    }
    Ok(())
}

/// senpi `ResolvedSession`.
#[derive(Debug, PartialEq, Eq)]
pub enum ResolvedSession {
    Path(String),
    Local(String),
    Global { path: String, cwd: String },
    NotFound(String),
}

/// Forwards a background retention prune failure to stderr in non-interactive modes.
fn forward_non_interactive_retention_warning(
    task: tokio::task::JoinHandle<Option<String>>,
    write_stderr: impl FnOnce(String) + Send + 'static,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if let Ok(Some(warning)) = task.await {
            write_stderr(format!("Warning: {warning}\n"));
        }
    })
}

/// Validates `sessionRetentionDays` synchronously and spawns the directory walk on a blocking
/// worker so startup never stalls on large session directories, while returning any operational
/// failure warning for runtime diagnostics / live UI delivery.
fn spawn_startup_retention_prune(
    setting: Option<f64>,
    keep: Option<&str>,
    root: std::path::PathBuf,
) -> Result<Option<tokio::task::JoinHandle<Option<String>>>, String> {
    let Some(days) = maho_core::session_manager::parse_retention_days(setting)? else {
        return Ok(None);
    };
    let keep = keep.map(str::to_owned);
    Ok(Some(tokio::task::spawn_blocking(move || {
        let keep_path = keep.as_deref().unwrap_or_default();
        match maho_core::session_manager::prune_sessions(
            &root,
            days,
            std::path::Path::new(keep_path),
            std::time::SystemTime::now(),
        ) {
            Ok(count) => {
                maho_core::hidden_stdout_log::append_debug_note(&format!(
                    "session retention pruned {count} session file(s) older than {days} day(s)"
                ));
                None
            }
            Err(error) => {
                let message = format!("Session retention failed for {}: {error}", root.display());
                maho_core::hidden_stdout_log::append_debug_note(&message);
                Some(message)
            }
        }
    })))
}

/// senpi main.ts:768: the warning for a `--session-id` that matches no project session. A delegated
/// child gets none: its orchestrator chose the id (the task runner passes every run a fresh one),
/// so the new session is what the id asked for. `env` is the process environment, which holds the
/// variables the task runner sets.
fn missing_session_warning(id: &str, env: impl Fn(&str) -> Option<String>) -> Option<String> {
    (!maho_ultrawork::switches::delegated_child(env)).then(|| {
        format!(
            "\x1b[33mWarning: No project session found with id '{id}'; \
             creating a new session with that id.\x1b[39m"
        )
    })
}

/// senpi `findLocalSessionByExactId`.
pub fn find_local_session_by_exact_id(
    session_id: &str,
    cwd: &str,
    session_dir: Option<&str>,
) -> Option<String> {
    use maho_core::session_discovery::{
        CwdFilter, SessionLookupScope, find_session_by_id_in_scopes,
    };
    let options = maho_core::paths::PathInputOptions::default();
    let scopes = match session_dir {
        Some(dir) => vec![SessionLookupScope {
            dir: std::path::PathBuf::from(maho_core::paths::normalize_path(dir, &options)),
            filter_cwd: None,
            is_shared: false,
        }],
        None => {
            let mut scopes = vec![SessionLookupScope {
                dir: std::path::PathBuf::from(maho_core::session_manager::get_default_session_dir(
                    cwd,
                )),
                filter_cwd: Some(CwdFilter::own_dir(cwd)),
                is_shared: false,
            }];
            scopes.extend(
                maho_core::shared_session_stores::shared_session_store_dirs(None)
                    .into_iter()
                    .map(|dir| SessionLookupScope {
                        dir: std::path::PathBuf::from(dir),
                        filter_cwd: Some(CwdFilter::shared_dir(cwd)),
                        is_shared: true,
                    }),
            );
            scopes
        }
    };
    find_session_by_id_in_scopes(&scopes, session_id, true).map(|(path, _)| path)
}

/// senpi `resolveSessionPath`: a path is resolved against `cwd`; otherwise the argument is an id or
/// id prefix matched in this project first, then across every project.
pub fn resolve_session_path(
    session_arg: &str,
    cwd: &str,
    session_dir: Option<&str>,
) -> ResolvedSession {
    use maho_core::session_discovery::{
        CwdFilter, SessionLookupScope, find_session_by_id_in_scopes,
    };
    if session_arg.contains('/') || session_arg.contains('\\') || session_arg.ends_with(".jsonl") {
        return ResolvedSession::Path(maho_core::paths::resolve_path(
            session_arg,
            cwd,
            &maho_core::paths::PathInputOptions::expanding_tilde(maho_core::config::home_dir()),
        ));
    }
    let options = maho_core::paths::PathInputOptions::default();
    let local_dir = session_dir
        .map(|dir| maho_core::paths::normalize_path(dir, &options))
        .unwrap_or_else(|| maho_core::session_manager::get_default_session_dir(cwd));
    let filter = maho_core::session_manager::session_dir_cwd_filter(cwd, &local_dir);
    let in_own_dir = filter.is_own_dir();
    let mut local_scopes = vec![SessionLookupScope {
        dir: std::path::PathBuf::from(&local_dir),
        filter_cwd: Some(filter),
        is_shared: false,
    }];
    if in_own_dir {
        local_scopes.extend(
            maho_core::shared_session_stores::shared_session_store_dirs(None)
                .into_iter()
                .map(|dir| SessionLookupScope {
                    dir: std::path::PathBuf::from(dir),
                    filter_cwd: Some(CwdFilter::shared_dir(cwd)),
                    is_shared: true,
                }),
        );
    }
    if let Some((path, _)) = find_session_by_id_in_scopes(&local_scopes, session_arg, false) {
        return ResolvedSession::Local(path);
    }
    let global_scopes: Vec<SessionLookupScope> = match session_dir {
        Some(dir) => vec![SessionLookupScope {
            dir: std::path::PathBuf::from(maho_core::paths::normalize_path(dir, &options)),
            filter_cwd: None,
            is_shared: false,
        }],
        None => {
            let mut scopes: Vec<SessionLookupScope> =
                std::fs::read_dir(maho_core::config::get_sessions_dir())
                    .map(|entries| {
                        entries
                            .filter_map(Result::ok)
                            .map(|entry| entry.path())
                            .filter(|path| path.is_dir())
                            .map(|dir| SessionLookupScope {
                                dir,
                                filter_cwd: None,
                                is_shared: false,
                            })
                            .collect()
                    })
                    .unwrap_or_default();
            let seen: std::collections::HashSet<String> = scopes
                .iter()
                .map(|scope| scope.dir.to_string_lossy().into_owned())
                .collect();
            for dir in maho_core::shared_session_stores::shared_session_store_dirs(None) {
                if !seen.contains(&dir) {
                    scopes.push(SessionLookupScope {
                        dir: std::path::PathBuf::from(dir),
                        filter_cwd: None,
                        is_shared: true,
                    });
                }
            }
            scopes
        }
    };
    if let Some((path, session_cwd)) =
        find_session_by_id_in_scopes(&global_scopes, session_arg, false)
    {
        return ResolvedSession::Global {
            path,
            cwd: session_cwd,
        };
    }
    ResolvedSession::NotFound(session_arg.to_owned())
}

/// senpi `promptConfirm`: `[y/N]` on stdin; EOF or a read error answers no.
fn prompt_confirm(message: &str) -> bool {
    use std::io::Write;
    print!("{message} [y/N] ");
    if std::io::stdout().flush().is_err() {
        return false;
    }
    let mut answer = String::new();
    match std::io::stdin().read_line(&mut answer) {
        Ok(0) | Err(_) => false,
        Ok(_) => matches!(answer.trim().to_lowercase().as_str(), "y" | "yes"),
    }
}

/// senpi main.ts:1033 `reportDiagnostics(collectSettingsDiagnosticsWithContext(startupSettingsManager,
/// "startup session lookup"))`.
pub fn report_startup_settings_diagnostics(
    settings: &maho_core::settings_manager::SettingsManager,
) {
    for diagnostic in maho_core::settings_diagnostics::collect_settings_diagnostics_with_context(
        settings,
        "startup session lookup",
    ) {
        maho_core::output_guard::maho_write_stderr(&format!("Warning: {}\n", diagnostic.message));
    }
}

/// senpi main.ts:1162-1166: `--session-dir` (path-normalized), then `<PREFIX>_CODING_AGENT_SESSION_DIR`
/// (tilde-expanded), then the `sessionDir` setting (path-normalized). Empty values count as unset.
pub fn resolve_session_dir(
    flag: Option<&str>,
    env: Option<&str>,
    setting: Option<&str>,
) -> Option<String> {
    let options =
        maho_core::paths::PathInputOptions::expanding_tilde(maho_core::config::home_dir());
    [flag, env, setting]
        .into_iter()
        .flatten()
        .find(|value| !value.is_empty())
        .map(|value| maho_core::paths::normalize_path(value, &options))
}

async fn admit_or_exit(
    session_file: &str,
    mode: AppMode,
    can_attach: bool,
    indicator: &mut super::startup_loading_indicator::StartupLoadingIndicator,
    parsed: &Args,
    cwd: &std::path::Path,
    auto_resize_images: bool,
) {
    let can_ask = mode == AppMode::Interactive
        && std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal();
    // The loading line gives way to what is said about a held session, and returns once it opens.
    let shared_indicator = std::cell::RefCell::new(&mut *indicator);
    let mut confirm = |question: String| -> super::session_opening::ConfirmFuture<'_> {
        shared_indicator.borrow_mut().pause();
        Box::pin(async move { prompt_confirm(&question) })
    };
    let mut err = |line: &str| {
        shared_indicator.borrow_mut().pause();
        maho_core::output_guard::maho_write_stderr(&format!("{line}\n"));
    };
    let mut io = super::session_opening::StartupAdmissionIo {
        can_ask,
        confirm: &mut confirm,
        err: &mut err,
        can_attach,
        lookup: None,
        stop: None,
    };
    match super::session_opening::admit_startup_session(Some(session_file), &mut io).await {
        super::session_opening::StartupAdmission::Open => {
            // #5756/#6059: `admit_startup_session` already refused or cancelled a held session above;
            // reaching `Open` with holders present is only possible in the narrow window after that
            // admission, before the TUI takes the terminal. Still wired so that window is covered.
            super::session_opening::prepare_session_opening(
                mode,
                || async move {
                    let native = super::session_opening::native_holder_probes()?;
                    let probes =
                        maho_rpc::session_held::HostGenerationProbes::from_process_env(&native);
                    match maho_core::foreign_session_holders::check_session_holders(
                        session_file,
                        &probes,
                    )
                    .await
                    {
                        maho_core::foreign_session_holders::CheckSessionHoldersOutcome::Holders(
                            holders,
                        ) if !holders.is_empty() => {
                            Some(maho_core::foreign_session_holders::held_session_refusal(
                                session_file,
                                &maho_core::foreign_session_holders::session_holders_from_holders(
                                    &holders,
                                ),
                            ))
                        }
                        _ => None,
                    }
                },
                &mut err,
            )
            .await;
            indicator.resume();
        }
        super::session_opening::StartupAdmission::Cancelled => {
            indicator.stop();
            std::process::exit(0);
        }
        super::session_opening::StartupAdmission::Refused => {
            indicator.stop();
            std::process::exit(super::session_opening::SESSION_HELD_EXIT_CODE);
        }
        super::session_opening::StartupAdmission::Attach(_target) => {
            match super::held_session_attach::held_session_attach_plan(
                parsed,
                cwd,
                auto_resize_images,
            )
            .await
            {
                Ok(super::held_session_attach::HeldSessionAttachPlan::Refusal(reason)) => {
                    indicator.stop();
                    eprintln!("\x1b[31mNot opened: {reason}\x1b[39m");
                    std::process::exit(1);
                }
                Ok(super::held_session_attach::HeldSessionAttachPlan::Startup(_)) => {
                    indicator.stop();
                    eprintln!(
                        "\x1b[31mNot opened: this session is open in a multi-session host; terminal --attach requires S18 attached-TUI (not yet ported).\x1b[39m"
                    );
                    std::process::exit(super::session_opening::SESSION_HELD_EXIT_CODE);
                }
                Err(error) => {
                    indicator.stop();
                    eprintln!("\x1b[31mError: {error}\x1b[39m");
                    std::process::exit(1);
                }
            }
        }
    }
}

async fn open_with_home_session_dir(
    path: &str,
    session_dir: Option<&str>,
    fallback_cwd: Option<&str>,
) -> Result<SessionManager, String> {
    let mut manager = SessionManager::open(path, session_dir, fallback_cwd, None)?;
    if session_dir.is_none() {
        manager.adopt_home_session_dir().await;
    }
    Ok(manager)
}

/// Opens the session of `manager` again, to continue in `cwd`. `manager` goes first: it holds the session's lock,
/// and the new one would report this very process as another one that has the session open.
async fn reopen_in_cwd(
    manager: SessionManager,
    path: &str,
    session_dir: Option<&str>,
    cwd: &str,
) -> Result<SessionManager, String> {
    drop(manager);
    open_with_home_session_dir(path, session_dir, Some(cwd)).await
}

/// senpi main.ts `openSessionOrExit`: admits held sessions, opens the file, and exits cleanly on failure.
async fn open_session_or_exit(
    path: &str,
    mode: AppMode,
    session_dir: Option<&str>,
    indicator: &mut super::startup_loading_indicator::StartupLoadingIndicator,
    parsed: &Args,
    cwd: &std::path::Path,
    auto_resize_images: bool,
) -> SessionManager {
    admit_or_exit(path, mode, true, indicator, parsed, cwd, auto_resize_images).await;
    match open_with_home_session_dir(path, session_dir, None).await {
        Ok(manager) => manager,
        Err(message) => {
            indicator.stop();
            eprintln!("\x1b[31mError: {message}\x1b[39m");
            std::process::exit(1);
        }
    }
}

pub fn fork_session(
    source_path: &str,
    cwd: &str,
    session_dir: Option<&str>,
    session_id: Option<&str>,
) -> Result<SessionManager, String> {
    let local_dir = session_dir
        .map(str::to_owned)
        .unwrap_or_else(|| maho_core::session_manager::get_default_session_dir(cwd));
    let local_dir_path = std::path::PathBuf::from(&local_dir);
    if let Some(id) = session_id
        && maho_core::session_discovery::find_session_by_id_in_dirs(
            std::slice::from_ref(&local_dir_path),
            id,
            true,
            None,
        )
        .is_some()
    {
        return Err(format!("Session already exists with id '{id}'"));
    }
    let filter = maho_core::session_manager::session_dir_cwd_filter(cwd, &local_dir);
    let resolved;
    let source_path = if source_path.contains('/')
        || source_path.contains('\\')
        || source_path.ends_with(".jsonl")
    {
        resolved = maho_core::paths::resolve_path(
            source_path,
            cwd,
            &maho_core::paths::PathInputOptions::expanding_tilde(maho_core::config::home_dir()),
        );
        resolved.as_str()
    } else {
        let matched = maho_core::session_discovery::find_session_by_id_in_dirs(
            std::slice::from_ref(&local_dir_path),
            source_path,
            false,
            Some(&filter),
        )
        .or_else(|| {
            let mut global_dirs = vec![local_dir_path.clone()];
            if session_dir.is_none()
                && let Ok(directories) = std::fs::read_dir(maho_core::config::get_sessions_dir())
            {
                let local_canon = std::fs::canonicalize(&local_dir_path).ok();
                for directory in directories
                    .filter_map(Result::ok)
                    .map(|entry| entry.path())
                    .filter(|path| path.is_dir())
                {
                    if directory == local_dir_path
                        || (local_canon.is_some()
                            && std::fs::canonicalize(&directory).ok() == local_canon)
                    {
                        continue;
                    }
                    global_dirs.push(directory);
                }
            }
            maho_core::session_discovery::find_session_by_id_in_dirs(
                &global_dirs,
                source_path,
                false,
                None,
            )
        });
        resolved = matched
            .map(|(path, _)| path)
            .ok_or_else(|| format!("No session found matching '{source_path}'"))?;
        resolved.as_str()
    };
    SessionManager::fork_from(
        source_path,
        cwd,
        session_dir,
        Some(maho_core::session_manager::NewSessionOptions {
            id: session_id.map(str::to_owned),
            parent_session: None,
            ..Default::default()
        }),
    )
}

#[cfg(test)]
mod quit_cleanup_tests {
    use super::run_bounded_quit_cleanup_within;
    use std::time::Duration;

    // `start_paused` advances virtual time, so the abandoned-teardown case costs no wall clock.
    #[tokio::test(start_paused = true)]
    async fn a_teardown_that_never_finishes_is_abandoned_at_the_cap() {
        // Given a teardown that never resolves (a settle the runtime cannot finish).
        let stuck = std::future::pending::<()>();
        // When it runs under a cap.
        let finished = run_bounded_quit_cleanup_within(Duration::from_millis(20), stuck).await;
        // Then the caller is released instead of waiting for it.
        assert!(!finished);
    }

    #[tokio::test(start_paused = true)]
    async fn a_finished_teardown_is_reported_as_finished() {
        let finished = run_bounded_quit_cleanup_within(Duration::from_secs(30), async {}).await;
        assert!(finished);
    }

    #[tokio::test]
    async fn background_retention_prune_surfaces_operational_failure_warning() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let missing_root = tmp.path().join("does-not-exist");
        let task = super::spawn_startup_retention_prune(Some(30.0), None, missing_root.clone())
            .expect("valid retention setting")
            .expect("prune task spawned");
        let warning = task
            .await
            .expect("blocking task completed")
            .expect("failure warning surfaced");
        assert!(
            warning.contains("Session retention failed for"),
            "unexpected warning: {warning}"
        );
    }

    #[tokio::test]
    async fn non_interactive_retention_warning_forwards_to_stderr_sink() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let missing_root = tmp.path().join("does-not-exist");
        let task = super::spawn_startup_retention_prune(Some(30.0), None, missing_root)
            .expect("valid retention setting")
            .expect("prune task spawned");
        let (tx, rx) = tokio::sync::oneshot::channel();
        super::forward_non_interactive_retention_warning(task, move |line| {
            let _ = tx.send(line);
        })
        .await
        .expect("forward task");
        let line = rx.await.expect("stderr warning emitted");
        assert!(
            line.starts_with("Warning: Session retention failed for "),
            "unexpected stderr line: {line}"
        );
        assert!(line.ends_with('\n'));
    }
}

#[cfg(test)]
mod reopen_in_cwd_tests {
    use super::reopen_in_cwd;
    use maho_core::session_manager::SessionManager;

    #[tokio::test]
    async fn a_session_whose_folder_is_gone_reports_a_lock_only_when_another_holds_it() {
        let temp = tempfile::tempdir().expect("temp dir");
        let text = |name: &str| temp.path().join(name).to_string_lossy().into_owned();
        let (gone, here, sessions) = (text("gone"), text("here"), text("sessions"));
        let mut manager = SessionManager::create(&gone, Some(&sessions), None);
        manager.append_message(serde_json::json!({"role": "user", "content": "a"}));
        manager.append_message(serde_json::json!({"role": "assistant", "content": []}));
        let file = manager.session_file().expect("session file").to_owned();
        let issue = maho_core::session_cwd::get_missing_session_cwd_issue(&manager, &here)
            .expect("the folder is gone");
        assert_eq!(issue.session_cwd, gone);

        let reopened = reopen_in_cwd(manager, &file, Some(&sessions), &here)
            .await
            .expect("reopen");
        assert_eq!(reopened.cwd(), here);
        assert_eq!(reopened.retention_lock_error(), None);

        // `reopened` still holds the lock here, as another mhc would.
        let second = SessionManager::open(&file, Some(&sessions), None, None).expect("open");
        let second = reopen_in_cwd(second, &file, Some(&sessions), &here)
            .await
            .expect("reopen");
        let warning = second.retention_lock_error().expect("the lock is taken");
        assert!(
            warning.contains("session lock is held by another process"),
            "{warning}"
        );
    }
}

#[cfg(test)]
mod missing_session_warning_tests {
    use super::missing_session_warning;
    use std::collections::HashMap;

    /// The environment the task runner gives a child (`RunSpec::child_env`) marks it as delegated.
    #[test]
    fn a_task_child_is_not_warned_about_the_session_id_its_runner_chose() {
        let run = maho_task::RunSpec {
            task_id: "Fix".into(),
            parent_session: Some("parent".into()),
            ..maho_task::RunSpec::default()
        };
        let env: HashMap<String, String> = run
            .child_env()
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect();
        assert_eq!(
            missing_session_warning("fresh", |name| env.get(name).cloned()),
            None
        );
    }

    #[test]
    fn any_other_process_is_warned_about_an_unmatched_session_id() {
        let warning = missing_session_warning("fresh", |_| None).expect("warning");
        assert!(warning.contains("'fresh'"), "{warning}");
    }
}
