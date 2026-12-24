use maho_cli::cli::args::Args;
use maho_cli::cli::host_runtime::{
    CliRuntimeConfiguration, CliRuntimeRequest, mount_agent_session_runtime,
    resolve_cli_initial_model, resolve_cli_path, resolve_launch_project_trust,
    resolve_runtime_project_trust,
};
use maho_core::project_trust::AppMode;

#[tokio::test]
async fn fresh_session_reports_the_origin_its_model_came_from() {
    let dir = tempfile::tempdir().expect("isolated model runtime");
    let agent = dir.path().join("agent");
    std::fs::create_dir_all(&agent).expect("agent dir");
    let cwd = dir.path().to_string_lossy();
    let runtime = maho_core::model_runtime::ModelRuntime::create_sync(
        maho_core::model_runtime::CreateModelRuntimeOptions {
            providers: Some(Vec::new()),
            ..Default::default()
        },
    )
    .expect("valid model runtime");
    let settings = maho_core::settings_manager::SettingsManager::create(
        &cwd,
        &agent.to_string_lossy(),
        &cwd,
        false,
    );
    let pinned = resolve_cli_initial_model(
        Some(("faux".to_owned(), "faux-1".to_owned())),
        None,
        false,
        &settings,
        &runtime,
        &[],
    )
    .await
    .expect("initial model");
    assert_eq!(pinned.provenance, Some("cli"));
    let automatic = resolve_cli_initial_model(None, None, false, &settings, &runtime, &[])
        .await
        .expect("initial model");
    assert_eq!(automatic.provenance, Some("first-available"));
    let continuing = resolve_cli_initial_model(None, None, true, &settings, &runtime, &[])
        .await
        .expect("initial model");
    assert_eq!(continuing.provenance, None);
    assert!(continuing.model.is_none());
}

fn scoped_fixture() -> (
    tempfile::TempDir,
    maho_ai::providers::faux::FauxProviderHandle,
    maho_core::model_runtime::ModelRuntime,
    maho_core::settings_manager::SettingsManager,
) {
    let dir = tempfile::tempdir().expect("isolated model runtime");
    let agent = dir.path().join("agent");
    std::fs::create_dir_all(&agent).expect("agent dir");
    let cwd = dir.path().to_string_lossy().into_owned();
    let provider = maho_ai::providers::faux::faux_provider(
        maho_ai::providers::faux::RegisterFauxProviderOptions {
            models: Some(
                ["qa-alpha", "qa-beta"]
                    .map(|id| maho_ai::providers::faux::FauxModelDefinition {
                        id: id.to_owned(),
                        reasoning: Some(true),
                        ..Default::default()
                    })
                    .to_vec(),
            ),
            ..Default::default()
        },
    )
    .expect("valid faux provider");
    std::fs::write(
        agent.join("settings.json"),
        "{\"defaultProvider\":\"faux\",\"defaultModel\":\"qa-beta\"}\n",
    )
    .expect("settings fixture");
    let mut runtime = maho_core::model_runtime::ModelRuntime::create_sync(
        maho_core::model_runtime::CreateModelRuntimeOptions {
            models_path: Some(dir.path().join("models.json")),
            auth_path: Some(dir.path().join("auth.json")),
            providers: Some(Vec::new()),
            ..Default::default()
        },
    )
    .expect("valid model runtime");
    runtime.register_native_provider(provider.provider.clone());
    runtime
        .register_provider(
            "faux",
            maho_core::provider_composer::ProviderConfigInput {
                config: maho_core::model_config_schema::ModelsJsonProvider {
                    api_key: Some("fixture-key".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect("configured provider");
    let catalog = runtime.get_models(None);
    for id in ["qa-alpha", "qa-beta"] {
        assert!(
            catalog
                .iter()
                .any(|model| model.provider == "faux" && model.id == id),
            "the fixture registers {id}"
        );
    }
    let settings = maho_core::settings_manager::SettingsManager::create(
        &cwd,
        &agent.to_string_lossy(),
        &cwd,
        false,
    );
    assert_eq!(
        settings.get_string("defaultModel").as_deref(),
        Some("qa-beta")
    );
    (dir, provider, runtime, settings)
}

#[tokio::test]
async fn a_scoped_selection_outranks_the_settings_default_and_reports_the_scoped_origin() {
    let (_dir, provider, runtime, settings) = scoped_fixture();
    let scope = maho_core::model_resolver::resolve_model_scope_from_models(
        &["qa-alpha:high".to_owned()],
        &provider.models,
    );
    assert_eq!(scope.scoped_models.len(), 1);
    assert_eq!(scope.scoped_models[0].model.id, "qa-alpha");
    let entries = maho_cli::cli::startup::session_model_entries(scope.scoped_models.clone())
        .expect("scoped entries");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].model.id, "qa-alpha");
    assert_eq!(
        entries[0].thinking_level,
        Some(maho_ai::types::ThinkingLevel::High)
    );
    let resolved =
        resolve_cli_initial_model(None, None, false, &settings, &runtime, &scope.scoped_models)
            .await
            .expect("initial model");
    assert_eq!(resolved.provenance, Some("scoped"));
    assert_eq!(
        resolved.model.as_ref().map(|model| model.id.as_str()),
        Some("qa-alpha")
    );
    assert_ne!(
        resolved.model.as_ref().map(|model| model.id.as_str()),
        settings.get_string("defaultModel").as_deref()
    );
    assert_eq!(
        resolved.thinking_level,
        Some(maho_ai::types::ModelThinkingLevel::High)
    );
    assert_eq!(
        resolved.thinking_selection.map(|selection| selection.level),
        Some(maho_ai::types::ModelThinkingLevel::High)
    );
}

#[tokio::test]
async fn an_explicit_pair_outranks_a_scoped_selection() {
    let (_dir, provider, runtime, settings) = scoped_fixture();
    let scope = maho_core::model_resolver::resolve_model_scope_from_models(
        &["qa-alpha:high".to_owned()],
        &provider.models,
    );
    let explicit = resolve_cli_initial_model(
        Some(("faux".to_owned(), "qa-beta".to_owned())),
        None,
        false,
        &settings,
        &runtime,
        &scope.scoped_models,
    )
    .await
    .expect("initial model");
    assert_eq!(explicit.provenance, Some("cli"));
    assert_eq!(
        explicit.model.as_ref().map(|model| model.id.as_str()),
        Some("qa-beta")
    );
    assert_ne!(
        explicit.model.as_ref().map(|model| model.id.as_str()),
        scope
            .scoped_models
            .first()
            .map(|scoped| scoped.model.id.as_str())
    );
}

#[tokio::test]
async fn a_resumed_session_resolves_no_model_and_keeps_no_origin() {
    let (_dir, provider, runtime, settings) = scoped_fixture();
    let scope = maho_core::model_resolver::resolve_model_scope_from_models(
        &["qa-alpha:high".to_owned()],
        &provider.models,
    );
    let resumed =
        resolve_cli_initial_model(None, None, true, &settings, &runtime, &scope.scoped_models)
            .await
            .expect("initial model");
    assert_eq!(resumed.provenance, None);
    assert!(resumed.model.is_none());
    assert!(resumed.thinking_level.is_none());
    assert!(resumed.thinking_selection.is_none());
}

#[tokio::test]
async fn initial_model_reports_availability_errors_instead_of_no_model() {
    let (dir, _provider, runtime, _) = scoped_fixture();
    runtime
        .credentials
        .set("faux", Some(serde_json::json!({"type":"invalid-fixture"})))
        .expect("invalid stored credential");
    let cwd = dir.path().to_string_lossy();
    let settings = maho_core::settings_manager::SettingsManager::create(
        &cwd,
        &dir.path().join("empty-agent").to_string_lossy(),
        &cwd,
        false,
    );
    let result = resolve_cli_initial_model(None, None, false, &settings, &runtime, &[]).await;
    assert!(result.is_err());
    assert!(runtime.get_error().is_some());
}

fn config(parsed: &Args) -> CliRuntimeConfiguration {
    let project = if cfg!(windows) {
        "C:\\tmp\\project"
    } else {
        "/tmp/project"
    };
    let agent = if cfg!(windows) {
        "C:\\tmp\\agent"
    } else {
        "/tmp/agent"
    };
    CliRuntimeConfiguration::from_parsed(parsed, project, agent, AppMode::Interactive)
}

/// A session worker re-reads its launch switches from the configuration it is sent, each on its own.
#[test]
fn a_worker_configuration_keeps_each_extension_switch() {
    let mounted = |parsed: &Args| {
        CliRuntimeConfiguration::from_worker_json(&config(parsed).to_worker_json())
            .expect("worker configuration")
            .extension_switches
    };
    for parsed in [
        Args::default(),
        Args {
            no_extensions: true,
            ..Default::default()
        },
        Args {
            no_memory: true,
            ..Default::default()
        },
        Args {
            no_memory_lanes: true,
            ..Default::default()
        },
        Args {
            no_mcp: true,
            ..Default::default()
        },
    ] {
        assert_eq!(mounted(&parsed), parsed.extension_switches());
    }
}

#[tokio::test]
async fn a_mounted_session_is_bound_to_the_per_runtime_cwd() {
    let dir = tempfile::tempdir().expect("isolated mount");
    let launch = dir.path().join("launch");
    let project = dir.path().join("project");
    let agent = dir.path().join("agent");
    for path in [&launch, &project, &agent] {
        std::fs::create_dir_all(path).expect("fixture directory");
    }
    let launch_text = launch.to_string_lossy().into_owned();
    let project_text = project.to_string_lossy().into_owned();
    let provider =
        maho_ai::providers::faux::faux_provider(Default::default()).expect("valid faux provider");
    let mut runtime = maho_core::model_runtime::ModelRuntime::create_sync(
        maho_core::model_runtime::CreateModelRuntimeOptions {
            models_path: Some(agent.join("models.json")),
            auth_path: Some(agent.join("auth.json")),
            providers: Some(Vec::new()),
            ..Default::default()
        },
    )
    .expect("valid model runtime");
    runtime.register_native_provider(provider.provider.clone());
    runtime
        .register_provider(
            "faux",
            maho_core::provider_composer::ProviderConfigInput {
                config: maho_core::model_config_schema::ModelsJsonProvider {
                    api_key: Some("fixture-key".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .expect("configured provider");
    let model = provider.get_model(Some("faux-1")).expect("fixture model");
    let config = CliRuntimeConfiguration {
        cwd: launch_text.clone(),
        agent_dir: agent.to_string_lossy().into_owned(),
        app_mode: AppMode::Rpc,
        ..Default::default()
    };
    let request = CliRuntimeRequest {
        cwd: Some(project_text.clone()),
        model: Some(model),
        ..Default::default()
    };
    let mounted = mount_agent_session_runtime(&config, request, Some(runtime), None)
        .await
        .expect("the runtime mounts");
    assert_eq!(mounted.runtime.cwd(), project_text.as_str());
    assert_eq!(mounted.session().cwd(), project_text.as_str());
    assert_ne!(mounted.session().cwd(), launch_text.as_str());
    let state = maho_rpc::rpc_session_state::build_rpc_session_state(mounted.session(), None);
    let lifecycle = &state["lifecycle"];
    assert_eq!(
        lifecycle["state"],
        mounted.session().lifecycle_snapshot()["state"]
    );
    assert!(lifecycle["state"].is_string());
    assert!(lifecycle["observedAt"].is_string());
    assert_eq!(
        state.get("pendingModelSwitch"),
        Some(&serde_json::Value::Null)
    );
    mounted.session().dispose().await;
}

#[test]
fn launch_profile_maps_provider_model_thinking_and_auto_title() {
    let parsed = Args {
        provider: Some("openai".to_owned()),
        model: Some("gpt-4o".to_owned()),
        thinking: Some("high".to_owned()),
        auto_title_sessions: true,
        ..Default::default()
    };
    let profile = config(&parsed).launch_profile();
    assert_eq!(
        profile.cwd,
        if cfg!(windows) {
            "C:\\tmp\\project"
        } else {
            "/tmp/project"
        }
    );
    assert_eq!(
        profile.creation_model,
        Some(("openai".to_owned(), "gpt-4o".to_owned()))
    );
    assert_eq!(profile.initial_thinking_level.as_deref(), Some("high"));
    assert_eq!(profile.auto_title, Some(true));
    assert_eq!(profile.permission_preset, None);
}

#[test]
fn launch_profile_omits_a_partial_creation_model() {
    let parsed = Args {
        provider: Some("openai".to_owned()),
        ..Default::default()
    };
    let profile = config(&parsed).launch_profile();
    assert_eq!(profile.creation_model, None);
    assert_eq!(profile.auto_title, None);
}

#[test]
fn metadata_launches_resolve_trust_as_a_print_run() {
    for parsed in [
        Args {
            help: true,
            ..Default::default()
        },
        Args {
            list_tips: true,
            ..Default::default()
        },
        Args {
            list_models: Some(String::new()),
            ..Default::default()
        },
    ] {
        assert_eq!(config(&parsed).trust_prompt_mode(), AppMode::Print);
    }
    assert_eq!(
        config(&Args::default()).trust_prompt_mode(),
        AppMode::Interactive
    );
}

#[test]
fn cli_paths_resolve_against_the_launch_cwd() {
    let (w, abs_x, rel_x_expected, abs_f, abs_tpl) = if cfg!(windows) {
        (
            "C:\\w",
            "C:\\abs\\x",
            "C:\\w\\rel\\x",
            "file:///C:/abs/f",
            "C:\\abs\\templates",
        )
    } else {
        (
            "/w",
            "/abs/x",
            "/w/rel/x",
            "file:///abs/f",
            "/abs/templates",
        )
    };
    assert_eq!(resolve_cli_path(w, abs_x), abs_x);
    assert_eq!(resolve_cli_path(w, "rel/x"), rel_x_expected);
    assert_eq!(resolve_cli_path(w, "npm:@x/y"), "npm:@x/y");
    assert_eq!(
        resolve_cli_path(w, "git:github.com/a/b"),
        "git:github.com/a/b"
    );
    assert_eq!(
        resolve_cli_path(w, abs_f),
        if cfg!(windows) {
            "C:\\abs\\f"
        } else {
            "/abs/f"
        }
    );
    let parsed = Args {
        skills: vec!["skills".to_owned()],
        prompt_templates: vec![abs_tpl.to_owned()],
        themes: vec!["themes".to_owned()],
        extensions: vec!["ext".to_owned()],
        ..Default::default()
    };
    let config = config(&parsed);
    let project = if cfg!(windows) {
        "C:\\tmp\\project"
    } else {
        "/tmp/project"
    };
    assert_eq!(
        config.resolved_skill_paths(),
        vec![
            std::path::Path::new(project)
                .join("skills")
                .to_string_lossy()
                .into_owned()
        ]
    );
    assert_eq!(
        config.resolved_prompt_template_paths(),
        vec![abs_tpl.to_owned()]
    );
    assert_eq!(
        config.resolved_theme_paths(),
        vec![
            std::path::Path::new(project)
                .join("themes")
                .to_string_lossy()
                .into_owned()
        ]
    );
    assert_eq!(
        config.resolved_extension_paths(),
        vec![
            std::path::Path::new(project)
                .join("ext")
                .to_string_lossy()
                .into_owned()
        ]
    );
}

#[test]
fn configuration_carries_the_parsed_session_directory() {
    let parsed = Args {
        session_dir: Some("/sessions".to_owned()),
        ..Default::default()
    };
    assert_eq!(config(&parsed).session_dir.as_deref(), Some("/sessions"));
}

fn trust_fixture() -> (tempfile::TempDir, String, String) {
    let dir = tempfile::tempdir().expect("trust fixture");
    let project = dir.path().join("project");
    std::fs::create_dir_all(project.join(".omo")).expect("project config dir");
    std::fs::write(project.join(".omo/settings.json"), "{}").expect("project settings");
    let agent = dir.path().join("agent");
    std::fs::create_dir_all(&agent).expect("agent dir");
    let project = project.to_string_lossy().into_owned();
    let agent = agent.to_string_lossy().into_owned();
    (dir, project, agent)
}

#[tokio::test]
async fn the_approve_override_trusts_the_runtime_project() {
    let (_dir, project, agent) = trust_fixture();
    let config = CliRuntimeConfiguration {
        cwd: project.clone(),
        agent_dir: agent,
        project_trust_override: Some(true),
        ..Default::default()
    };
    assert!(
        resolve_runtime_project_trust(
            &config,
            &project,
            AppMode::Print,
            false,
            Box::new(|_, _| None)
        )
        .await
    );
}

#[tokio::test]
async fn a_saved_trust_decision_is_honoured_and_cached_per_cwd() {
    let (_dir, project, agent) = trust_fixture();
    maho_core::trust_manager::ProjectTrustStore::new(&agent)
        .set(&project, Some(true))
        .expect("saved decision");
    let config = CliRuntimeConfiguration {
        cwd: project.clone(),
        agent_dir: agent,
        ..Default::default()
    };
    assert!(
        resolve_runtime_project_trust(
            &config,
            &project,
            AppMode::Print,
            false,
            Box::new(|_, _| None)
        )
        .await
    );
    assert_eq!(
        config
            .project_trust_by_cwd
            .lock()
            .expect("cache")
            .get(&project)
            .copied(),
        Some(true)
    );
}

#[tokio::test]
async fn an_unsaved_project_without_ui_stays_untrusted() {
    let (_dir, project, agent) = trust_fixture();
    let config = CliRuntimeConfiguration {
        cwd: project.clone(),
        agent_dir: agent,
        ..Default::default()
    };
    assert!(
        !resolve_runtime_project_trust(
            &config,
            &project,
            AppMode::Print,
            false,
            Box::new(|_, _| None)
        )
        .await
    );
}

/// senpi test/suite/regressions/issue-3414-full-access-project-trust.test.ts: a session opened with the
/// `full-access` preset trusts its project without asking, for that session only.
fn full_access_profile(
    cwd: &str,
    preset: &str,
) -> maho_core::agent_session_runtime::AgentSessionLaunchProfile {
    maho_core::agent_session_runtime::AgentSessionLaunchProfile {
        cwd: cwd.to_owned(),
        permission_preset: Some(preset.to_owned()),
        ..Default::default()
    }
}

async fn launch_trust(
    config: &CliRuntimeConfiguration,
    project: &str,
    preset: &str,
) -> maho_cli::cli::host_runtime::LaunchProjectTrust {
    resolve_launch_project_trust(
        config,
        project,
        AppMode::Rpc,
        false,
        Box::new(|_, _| None),
        Some(&full_access_profile(project, preset)),
    )
    .await
}

#[tokio::test]
async fn a_full_access_session_trusts_its_project_and_saves_no_trust_decision() {
    let (_dir, project, agent) = trust_fixture();
    let config = CliRuntimeConfiguration {
        cwd: project.clone(),
        agent_dir: agent.clone(),
        app_mode: AppMode::Rpc,
        ..Default::default()
    };
    let trust = launch_trust(&config, &project, "full-access").await;
    assert!(trust.trusted);
    assert!(trust.trust_from_full_access);
    let settings = trust.settings_manager(&project, &agent);
    assert!(settings.is_trust_from_full_access());
    assert_eq!(
        maho_core::trust_manager::ProjectTrustStore::new(&agent).get(&project),
        Ok(None)
    );
    assert!(
        config
            .project_trust_by_cwd
            .lock()
            .expect("cache")
            .is_empty()
    );
}

#[tokio::test]
async fn an_ask_session_in_the_same_host_does_not_inherit_a_full_access_sessions_trust() {
    let (_dir, project, agent) = trust_fixture();
    let config = CliRuntimeConfiguration {
        cwd: project.clone(),
        agent_dir: agent,
        app_mode: AppMode::Rpc,
        ..Default::default()
    };
    assert!(launch_trust(&config, &project, "full-access").await.trusted);
    let ask = launch_trust(&config, &project, "ask").await;
    assert!(!ask.trusted);
    assert!(!ask.trust_from_full_access);
}

#[tokio::test]
async fn a_saved_do_not_trust_still_wins_under_full_access() {
    let (_dir, project, agent) = trust_fixture();
    maho_core::trust_manager::ProjectTrustStore::new(&agent)
        .set(&project, Some(false))
        .expect("saved decision");
    let config = CliRuntimeConfiguration {
        cwd: project.clone(),
        agent_dir: agent,
        app_mode: AppMode::Rpc,
        ..Default::default()
    };
    let trust = launch_trust(&config, &project, "full-access").await;
    assert!(!trust.trusted);
    assert!(!trust.trust_from_full_access);
}

#[tokio::test]
async fn a_saved_trust_under_full_access_is_not_withdrawn_with_the_preset() {
    let (_dir, project, agent) = trust_fixture();
    maho_core::trust_manager::ProjectTrustStore::new(&agent)
        .set(&project, Some(true))
        .expect("saved decision");
    let config = CliRuntimeConfiguration {
        cwd: project.clone(),
        agent_dir: agent,
        app_mode: AppMode::Rpc,
        ..Default::default()
    };
    let trust = launch_trust(&config, &project, "full-access").await;
    assert!(trust.trusted);
    assert!(!trust.trust_from_full_access);
}

#[tokio::test]
async fn the_global_full_access_preset_counts_when_the_session_names_none() {
    let (_dir, project, agent) = trust_fixture();
    std::fs::write(
        std::path::Path::new(&agent).join("settings.json"),
        r#"{"permissionPreset":"full-access"}"#,
    )
    .expect("global settings");
    let config = CliRuntimeConfiguration {
        cwd: project.clone(),
        agent_dir: agent,
        app_mode: AppMode::Rpc,
        ..Default::default()
    };
    let trust = resolve_launch_project_trust(
        &config,
        &project,
        AppMode::Rpc,
        false,
        Box::new(|_, _| None),
        None,
    )
    .await;
    assert!(trust.trusted);
    assert!(trust.trust_from_full_access);
}

/// senpi `trustStore.get` throws on a corrupt trust.json: the launch does not trust the project, even when
/// `defaultProjectTrust` is "always", and says why.
#[tokio::test]
async fn a_corrupt_trust_store_fails_closed_at_launch() {
    let (_dir, project, agent) = trust_fixture();
    std::fs::write(
        std::path::Path::new(&agent).join("settings.json"),
        r#"{"defaultProjectTrust":"always"}"#,
    )
    .expect("global settings");
    std::fs::write(std::path::Path::new(&agent).join("trust.json"), "not json")
        .expect("corrupt trust.json");
    let config = CliRuntimeConfiguration {
        cwd: project.clone(),
        agent_dir: agent,
        app_mode: AppMode::Interactive,
        ..Default::default()
    };
    let trust = resolve_launch_project_trust(
        &config,
        &project,
        AppMode::Interactive,
        true,
        Box::new(|_, options| options.first().cloned()),
        None,
    )
    .await;
    assert!(!trust.trusted);
    assert!(!trust.trust_from_full_access);
    assert!(
        trust
            .warnings
            .iter()
            .any(|warning| warning.contains("trust store unreadable"))
    );
    assert!(
        config
            .project_trust_by_cwd
            .lock()
            .expect("cache")
            .is_empty()
    );
}
