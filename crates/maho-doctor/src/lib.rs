//! Read-only harness diagnostics, shared by `mhc doctor` and the interactive `/doctor`: the
//! configuration files that were found and loaded, configuration problems, the active
//! configuration profile, the model the session-start model profile resolves to, project trust, the
//! credential store, task-category coverage and the ast-grep program, built on the clean-room
//! `maho-config`, `maho-model-select`, `maho-task` and `maho-ast-grep` crates.

use maho_ast_grep::Toolchain;
use maho_model_select::{
    Exclusions, ModelProfile, ProfileResolution, declared_providers, effective_profile,
    merge_profiles, resolve_default, resolve_profile,
};
use std::path::{Path, PathBuf};

/// `id (Display name)` when the display name differs from the id, else the id.
fn profile_label(profiles: &[ModelProfile], id: &str) -> String {
    profiles
        .iter()
        .find(|p| p.id == id && p.display_name != id)
        .map_or_else(|| id.to_owned(), |p| format!("{id} ({})", p.display_name))
}

/// One report: its lines and the exit code (1 when a check failed).
#[derive(Debug, PartialEq, Eq)]
pub struct DoctorReport {
    pub lines: Vec<String>,
    pub failed: bool,
}

/// The machine inputs of a report, injectable for tests.
#[derive(Clone, Debug)]
pub struct DoctorInputs {
    /// The agent directory holding `trust.json` and `auth.json`.
    pub agent_dir: PathBuf,
    /// Where the ast-grep program is searched.
    pub toolchain: Toolchain,
    /// Problems the model runtime reported while registering providers.
    pub provider_problems: Vec<String>,
    /// Whether the project at the first argument has local resources that need a trust decision
    /// (the second argument is the home to leave out). The production walk also reads every
    /// directory above the project, so a test that is about the report replaces it and stays
    /// independent of where its temporary directory sits.
    pub project_needs_trust: fn(&str, Option<&str>) -> bool,
}

impl DoctorInputs {
    /// The inputs of this process: its agent directory and environment.
    pub fn from_process() -> Self {
        Self {
            agent_dir: PathBuf::from(maho_core::config::get_agent_dir()),
            toolchain: Toolchain::from_env(),
            provider_problems: Vec::new(),
            project_needs_trust: maho_core::trust_manager::has_trust_requiring_project_resources,
        }
    }
}

/// `provider/id` of every model with usable credentials, from `<agent dir>/models.json` and
/// `auth.json`, offline. `None` when the model runtime cannot be created.
pub fn available_models() -> Result<Option<Vec<String>>, String> {
    Ok(model_inventory()?.map(|inventory| inventory.available))
}

/// The available models and the problems met while registering providers.
#[derive(Clone, Debug, Default)]
pub struct ModelInventory {
    pub available: Vec<String>,
    pub provider_problems: Vec<String>,
}

/// [`available_models`] plus the provider registration problems of the same runtime.
pub fn model_inventory() -> Result<Option<ModelInventory>, String> {
    let agent = std::path::PathBuf::from(maho_core::config::get_agent_dir());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    Ok(runtime.block_on(async {
        let models = maho_core::model_runtime::ModelRuntime::create(
            maho_core::model_runtime::CreateModelRuntimeOptions {
                models_path: Some(agent.join("models.json")),
                auth_path: Some(agent.join("auth.json")),
                agent_dir: Some(agent.clone()),
                allow_model_network: Some(false),
                ..Default::default()
            },
        )
        .await
        .ok()?;
        let available = models.get_available(None).await.ok()?;
        Some(ModelInventory {
            available: available
                .iter()
                .map(|model| format!("{}/{}", model.provider, model.id))
                .collect(),
            provider_problems: models
                .get_error()
                .map(|errors| {
                    errors
                        .split("\n\n")
                        .filter(|error| !error.trim().is_empty())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
        })
    }))
}

/// Builds the report for `cwd`. `available` is `None` when the model list could not be read.
pub fn build_report(
    cwd: &Path,
    env: &maho_config::Env,
    available: Option<&[String]>,
) -> DoctorReport {
    build_report_with(cwd, env, available, &DoctorInputs::from_process())
}

/// [`build_report`] with explicit machine inputs.
pub fn build_report_with(
    cwd: &Path,
    env: &maho_config::Env,
    available: Option<&[String]>,
    inputs: &DoctorInputs,
) -> DoctorReport {
    let loaded = maho_config::load_native(cwd, env);
    let mut lines = vec!["Configuration".to_owned()];
    if loaded.sources.is_empty() {
        lines.push("  no configuration file locations".to_owned());
    }
    for source in &loaded.sources {
        let state = if source.loaded {
            "loaded"
        } else if source.exists {
            "not loaded"
        } else {
            "not found"
        };
        lines.push(format!(
            "  {:<8}{}  ({state})",
            source.scope.as_str(),
            maho_config::display_path(&source.path, &loaded.home)
        ));
    }
    lines.push(format!(
        "  profile {}",
        loaded.profile.as_deref().unwrap_or("(none)")
    ));
    let problems = maho_config::doctor_lines(&loaded.diagnostics, &loaded.home);
    if problems.is_empty() {
        lines.push("PASS configuration has no problems".to_owned());
    }
    lines.extend(problems.into_iter().map(|line| format!("WARN {line}")));

    lines.push(String::new());
    lines.push("Model profile".to_owned());
    let view = &loaded.view;
    let configured = view
        .get("model_profile")
        .and_then(serde_json::Value::as_str);
    let model_profiles = view.get("model_profiles");
    let profiles = merge_profiles(model_profiles);
    let active = effective_profile(configured, model_profiles);
    lines.push(format!(
        "  active  {}",
        active.as_deref().map_or_else(
            || "(default lanes)".to_owned(),
            |id| profile_label(&profiles, id)
        )
    ));
    let declared = declared_providers(&inputs.agent_dir);
    match available {
        None => lines.push("WARN cannot read the available models".to_owned()),
        Some(available) => {
            lines.push(format!("  models  {} available", available.len()));
            let exclusions = Exclusions::default();
            let result = match &active {
                Some(name) => resolve_profile(&profiles, name, available, &exclusions, &declared),
                None => resolve_default(&profiles, available, &exclusions, &declared),
            };
            match result {
                ProfileResolution::Resolved {
                    profile,
                    provider,
                    model_id,
                    reasoning,
                    skipped,
                    ..
                } => {
                    if active.is_none() {
                        lines.push(format!("  lane    {}", profile_label(&profiles, &profile)));
                    }
                    let reasoning = reasoning.map(|r| format!(" ({r})")).unwrap_or_default();
                    lines.push(format!(
                        "PASS {profile} resolves to {provider}/{model_id}{reasoning}"
                    ));
                    if !skipped.is_empty() {
                        lines.push(format!("  skipped {}", skipped.join(", ")));
                    }
                    if let Some(caution) = profiles
                        .iter()
                        .find(|p| p.id == profile)
                        .and_then(|p| p.caution.as_deref())
                    {
                        lines.push(format!("  caution {caution}"));
                    }
                }
                ProfileResolution::Unavailable { profile, chain } => lines.push(format!(
                    "WARN {profile}: no model is available (tried {})",
                    chain.join(", ")
                )),
                ProfileResolution::Empty { profile } => {
                    lines.push(format!("WARN {profile}: the profile lists no models"));
                }
                ProfileResolution::Unknown { message, .. } => {
                    lines.push(format!("FAIL {message}"));
                }
            }
        }
    }

    lines.push(String::new());
    lines.push("Project trust".to_owned());
    lines.extend(trust_lines(cwd, &loaded, inputs));

    lines.push(String::new());
    lines.push("Credentials".to_owned());
    lines.extend(credential_lines(&inputs.agent_dir));

    lines.push(String::new());
    lines.push("Task categories".to_owned());
    lines.extend(category_lines(Some(view), available));
    lines.extend(
        inputs
            .provider_problems
            .iter()
            .map(|problem| format!("WARN provider not registered: {problem}")),
    );

    lines.push(String::new());
    lines.push("ast-grep".to_owned());
    lines.extend(ast_grep_lines(&inputs.toolchain));

    let failed = any_failed(&lines);
    DoctorReport { lines, failed }
}

/// True when a verdict line reports a failure.
pub fn any_failed(lines: &[String]) -> bool {
    lines.iter().any(|line| line.starts_with("FAIL "))
}

/// Project trust: whether the project-local resources of `cwd` are trusted. An untrusted project
/// is a warning, so scripts that run the doctor in such a checkout still succeed.
fn trust_lines(cwd: &Path, loaded: &maho_config::LoadResult, inputs: &DoctorInputs) -> Vec<String> {
    let cwd_text = cwd.to_string_lossy();
    let home = loaded.home.to_string_lossy();
    let project_config = loaded
        .sources
        .iter()
        .any(|source| source.scope == maho_config::Scope::Project && source.exists);
    if !project_config && !(inputs.project_needs_trust)(&cwd_text, Some(home.as_ref())) {
        return vec!["PASS no project-local resources here need trust".to_owned()];
    }
    let store = inputs.agent_dir.join("trust.json");
    let data = match maho_core::trust_manager::read_trust_file(&store.to_string_lossy()) {
        Ok(data) => data,
        Err(_) => {
            return vec![format!(
                "WARN the trust store {} cannot be read; the project's trust is unknown",
                maho_config::display_path(&store, &loaded.home)
            )];
        }
    };
    match maho_core::trust_manager::find_nearest_trust_entry(&data, &cwd_text) {
        Some(entry) if entry.decision => {
            vec![format!("PASS project trusted ({})", entry.path)]
        }
        Some(entry) => vec![
            format!(
                "WARN project not trusted ({}): its local configuration, skills and extensions are ignored",
                entry.path
            ),
            "  start mhc here and choose to trust the folder to use them".to_owned(),
        ],
        None => vec![
            "WARN no trust decision for this project yet; mhc asks on the next start".to_owned(),
        ],
    }
}

/// Credential store: parsed and repaired in memory only; its content is never printed.
fn credential_lines(agent_dir: &Path) -> Vec<String> {
    let path = agent_dir.join("auth.json");
    let content = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return vec!["PASS no stored credentials".to_owned()];
        }
        Err(_) => {
            return vec![
                "FAIL the credential store auth.json cannot be read; fix its permissions or log in again"
                    .to_owned(),
            ];
        }
    };
    match maho_core::auth_store_load_error::parse_auth_document(&content) {
        Ok(data) => {
            let (data, _) = maho_core::auth_storage::repair_poisoned_pool_slots(&data);
            let count = data.len();
            let noun = if count == 1 { "provider" } else { "providers" };
            vec![format!("PASS credential store holds {count} {noun}")]
        }
        Err(error) => vec![format!(
            "FAIL the credential store auth.json is invalid: {}",
            error.reason
        )],
    }
}

fn provider_of(model: &str) -> Option<&str> {
    model.split_once('/').map(|(provider, _)| provider)
}

fn model_part(model: &str) -> &str {
    let model = model.split_once('/').map_or(model, |(_, id)| id);
    model.split([':', '(']).next().unwrap_or(model).trim()
}

fn is_available(model: &str, available: &[String]) -> bool {
    available
        .iter()
        .any(|entry| entry == model || (provider_of(model).is_none() && model_part(entry) == model))
}

/// Task-category coverage (A17): every enabled configured category resolved with the task
/// layer's chooser, without a parent fallback, against the available models.
fn category_lines(view: Option<&serde_json::Value>, available: Option<&[String]>) -> Vec<String> {
    let names = maho_task::models::category_names(view);
    if names.is_empty() {
        return vec!["PASS no task categories are configured".to_owned()];
    }
    let Some(available) = available else {
        return vec![
            "WARN task categories cannot be checked without the available models".to_owned(),
        ];
    };
    let Some(agent) = maho_task::bundled_agents().into_iter().next() else {
        return vec!["WARN task categories cannot be checked: no task agent is bundled".to_owned()];
    };
    let context = maho_task::ModelContext {
        view,
        available,
        parent_model: None,
    };
    let mut usable = Vec::new();
    let mut problems = Vec::new();
    for name in &names {
        let request = maho_task::ModelRequest {
            explicit_model: None,
            category: Some(name.as_str()),
        };
        let chosen = maho_task::choose_model(&agent, &request, &context)
            .ok()
            .and_then(|choice| choice.model);
        if chosen.is_some_and(|model| is_available(&model, available)) {
            usable.push(name.clone());
        } else {
            problems.push(category_problem(
                name,
                &maho_task::models::category_models(view, name),
                available,
            ));
        }
    }
    if problems.is_empty() {
        return vec![format!(
            "PASS task categories: all {} usable with your connected providers",
            names.len()
        )];
    }
    let listed = if usable.is_empty() {
        "none".to_owned()
    } else {
        usable.join(", ")
    };
    let mut lines = vec![format!(
        "WARN task categories: {} of {} usable ({listed})",
        usable.len(),
        names.len()
    )];
    lines.extend(problems);
    lines
}

/// Why one category has no usable model, and how to fix it.
fn category_problem(name: &str, models: &[String], available: &[String]) -> String {
    let pin = format!("categories.{name}.model");
    if models.is_empty() {
        return format!("WARN category {name}: it names no model; set {pin}");
    }
    let chain: Vec<&str> = models
        .iter()
        .filter_map(|model| provider_of(model))
        .collect();
    for model in models {
        let wanted = model_part(model);
        if let Some(entry) = available.iter().find(|entry| {
            model_part(entry) == wanted
                && provider_of(entry).is_some_and(|provider| !chain.contains(&provider))
        }) {
            let provider = provider_of(entry).unwrap_or_default();
            return format!(
                "WARN category {name}: only {provider}, which its models do not list, serves {wanted}; opt in with {pin} = \"{entry}\""
            );
        }
    }
    let connected = chain.iter().any(|provider| {
        available
            .iter()
            .any(|entry| provider_of(entry) == Some(provider))
    });
    if connected {
        format!(
            "WARN category {name}: your connected providers serve none of its models; pin {pin}"
        )
    } else {
        let mut providers: Vec<&str> = Vec::new();
        for provider in &chain {
            if !providers.contains(provider) {
                providers.push(provider);
            }
        }
        let listed = if providers.is_empty() {
            "(none named)".to_owned()
        } else {
            providers.join(", ")
        };
        format!(
            "WARN category {name}: none of its providers is connected ({listed}); run /login <provider> or pin {pin}"
        )
    }
}

/// The ast-grep program: found (PASS with its path) or missing (WARN with install hints).
fn ast_grep_lines(toolchain: &Toolchain) -> Vec<String> {
    match resolve_ast_grep(toolchain) {
        Some(path) => vec![format!("PASS ast-grep found at {}", path.display())],
        None => {
            let mut lines = vec![format!(
                "WARN ast-grep not found: the ast-grep tools are unavailable (install it or set {})",
                maho_ast_grep::resolve::SG_PATH_ENV
            )];
            lines.extend(
                toolchain
                    .install_hints()
                    .into_iter()
                    .map(|hint| format!("  {hint}")),
            );
            lines
        }
    }
}

/// Runs the async resolver on its own thread and runtime, so the report can be built from inside
/// or outside an async context.
fn resolve_ast_grep(toolchain: &Toolchain) -> Option<PathBuf> {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .ok()?;
                runtime
                    .block_on(maho_ast_grep::resolve::resolve(toolchain))
                    .ok()
            })
            .join()
            .ok()
            .flatten()
    })
}

/// A source of extra lines for the interactive `/doctor`, given the session's working directory
/// and its session id (a subsystem may have bound the session to state other than the
/// directory's).
pub type ExtraLines = std::sync::Arc<dyn Fn(&Path, &str) -> Vec<String> + Send + Sync>;

static EXTRA_LINES: std::sync::Mutex<std::collections::BTreeMap<String, ExtraLines>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Register (or replace) the extra-line source `name`; an extension that owns a subsystem adds its
/// one-line summary this way without the interactive mode depending on it.
pub fn register_extra_lines(name: &str, source: ExtraLines) {
    EXTRA_LINES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(name.to_owned(), source);
}

/// The lines of every registered source for session `session_id` in `cwd`, in name order.
pub fn extra_lines(cwd: &Path, session_id: &str) -> Vec<String> {
    let sources: Vec<ExtraLines> = EXTRA_LINES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .values()
        .cloned()
        .collect();
    sources
        .iter()
        .flat_map(|source| source(cwd, session_id))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_for(home: &Path) -> maho_config::Env {
        let home = home.to_string_lossy().into_owned();
        [
            ("HOME".to_owned(), home.clone()),
            ("USERPROFILE".to_owned(), home),
        ]
        .into_iter()
        .collect()
    }

    fn inputs(agent_dir: &Path) -> DoctorInputs {
        DoctorInputs {
            agent_dir: agent_dir.to_path_buf(),
            toolchain: Toolchain::default(),
            provider_problems: Vec::new(),
            project_needs_trust: maho_core::trust_manager::has_trust_requiring_project_resources,
        }
    }

    fn report_in(cwd: &Path, home: &Path, available: Option<&[String]>) -> DoctorReport {
        build_report_with(cwd, &env_for(home), available, &inputs(&home.join("agent")))
    }

    fn section<'a>(report: &'a DoctorReport, title: &str) -> Vec<&'a str> {
        report
            .lines
            .iter()
            .skip_while(|line| line.as_str() != title)
            .skip(1)
            .take_while(|line| !line.is_empty())
            .map(String::as_str)
            .collect()
    }

    fn canonical(path: &Path) -> String {
        std::fs::canonicalize(path)
            .expect("canonical path")
            .to_string_lossy()
            .into_owned()
    }

    #[test]
    fn reports_sources_problems_and_unknown_profile() {
        let home = tempfile::tempdir().expect("home");
        let project = home.path().join("work");
        std::fs::create_dir_all(project.join(".omo")).expect("project dir");
        std::fs::create_dir_all(home.path().join(".omo")).expect("user dir");
        std::fs::write(
            home.path().join(".omo/omo.jsonc"),
            r#"{ "model_profile": "no-such-profile" }"#,
        )
        .expect("user config");
        std::fs::write(project.join(".omo/omo.jsonc"), "{ not json").expect("project config");
        let report = report_in(&project, home.path(), Some(&[]));
        let text = report.lines.join("\n");
        assert!(text.contains("~/.omo/omo.jsonc  (loaded)"), "{text}");
        assert!(text.contains("(not loaded)"), "{text}");
        assert!(text.contains("WARN config:"), "{text}");
        assert!(
            text.contains("FAIL unknown model profile \"no-such-profile\""),
            "{text}"
        );
        assert!(report.failed);
    }

    #[test]
    fn default_lanes_resolve_against_available_models() {
        let home = tempfile::tempdir().expect("home");
        let profiles = merge_profiles(None);
        let rung = profiles
            .iter()
            .find(|profile| profile.id == maho_model_select::DEFAULT_PROFILE_ORDER[0])
            .and_then(|profile| profile.rungs.iter().find(|rung| !rung.providers.is_empty()))
            .expect("a built-in rung with a provider");
        let available = vec![format!(
            "{}/{}",
            rung.providers[0],
            maho_model_select::model_id_for_provider(&rung.providers[0], &rung.model)
        )];
        let report = report_in(home.path(), home.path(), Some(&available));
        let text = report.lines.join("\n");
        assert!(
            text.contains("PASS configuration has no problems"),
            "{text}"
        );
        assert!(text.contains("active  (default lanes)"), "{text}");
        assert!(
            text.contains(&format!("resolves to {}", available[0])),
            "{text}"
        );
        assert!(!report.failed, "{text}");
    }

    #[test]
    fn registered_sources_add_their_lines() {
        register_extra_lines(
            "test-source",
            std::sync::Arc::new(|cwd: &Path, session: &str| {
                vec![format!("seen {} in {session}", cwd.display())]
            }),
        );
        assert!(extra_lines(Path::new("/w"), "s1").contains(&"seen /w in s1".to_owned()));
    }

    #[test]
    fn missing_model_list_is_a_warning() {
        let home = tempfile::tempdir().expect("home");
        let report = report_in(home.path(), home.path(), None);
        assert!(
            report
                .lines
                .contains(&"WARN cannot read the available models".to_owned())
        );
        assert!(!report.failed);
    }

    #[test]
    fn given_a_declared_gateway_when_doctor_runs_then_the_default_lane_resolves_on_it() {
        let home = tempfile::tempdir().expect("home");
        let agent_dir = home.path().join("agent");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        std::fs::write(
            agent_dir.join("models.json"),
            r#"{"providers": {"gw": {"baseUrl": "https://gw.invalid", "models": [{"id": "claude-opus-5-5"}]}}}"#,
        )
        .expect("models.json");
        let available = vec!["gw/claude-opus-5-5".to_owned()];
        let report = report_in(home.path(), home.path(), Some(&available));
        let text = report.lines.join("\n");
        assert!(
            text.contains("PASS daily-normal resolves to gw/claude-opus-5-5 (medium)"),
            "{text}"
        );
        assert!(
            text.contains("  lane    daily-normal (Daily \u{00b7} Normal)"),
            "{text}"
        );
        assert!(!text.contains("  caution "), "{text}");
    }

    #[test]
    fn given_an_obsessive_profile_when_doctor_runs_then_label_and_caution_are_shown() {
        let home = tempfile::tempdir().expect("home");
        std::fs::create_dir_all(home.path().join(".omo")).expect("user dir");
        std::fs::write(
            home.path().join(".omo/omo.jsonc"),
            r#"{ "model_profile": "geeky-normal" }"#,
        )
        .expect("user config");
        let available = vec!["openai/gpt-6.2-astra".to_owned()];
        let report = report_in(home.path(), home.path(), Some(&available));
        let text = report.lines.join("\n");
        assert!(
            text.contains("  active  geeky-normal (Obsessive \u{00b7} Normal)"),
            "{text}"
        );
        assert!(
            text.contains("PASS geeky-normal resolves to openai/gpt-6.2-astra (medium)"),
            "{text}"
        );
        assert!(
            text.contains(&format!(
                "  caution {}",
                maho_model_select::OBSESSIVE_CAUTION
            )),
            "{text}"
        );
    }

    #[test]
    fn given_no_project_resources_when_doctor_runs_then_trust_passes() {
        let home = tempfile::tempdir().expect("home");
        let project = home.path().join("plain");
        std::fs::create_dir_all(&project).expect("project");
        // Given that the machine reports no project resources: the real walk also reads the
        // directories above the fixture, so where the temporary directory sits would decide.
        let mut inputs = inputs(&home.path().join("agent"));
        inputs.project_needs_trust = |_, _| false;
        let report = build_report_with(&project, &env_for(home.path()), Some(&[]), &inputs);
        let trust = section(&report, "Project trust");
        assert_eq!(trust.len(), 1, "{trust:?}");
        assert!(trust[0].starts_with("PASS "), "{trust:?}");
    }

    fn project_with_config(home: &Path) -> PathBuf {
        let project = home.join("work");
        std::fs::create_dir_all(project.join(".omo")).expect("project dir");
        std::fs::write(project.join(".omo/omo.jsonc"), "{}").expect("project config");
        project
    }

    fn write_trust(home: &Path, content: &str) {
        let agent = home.join("agent");
        std::fs::create_dir_all(&agent).expect("agent dir");
        std::fs::write(agent.join("trust.json"), content).expect("trust store");
    }

    #[test]
    fn given_project_config_without_decision_when_doctor_runs_then_trust_warns() {
        let home = tempfile::tempdir().expect("home");
        let project = project_with_config(home.path());
        let report = report_in(&project, home.path(), Some(&[]));
        let trust = section(&report, "Project trust");
        assert!(trust[0].starts_with("WARN "), "{trust:?}");
        assert!(!report.failed);
    }

    #[test]
    fn given_untrusted_project_when_doctor_runs_then_trust_warns_without_failing() {
        let home = tempfile::tempdir().expect("home");
        let project = project_with_config(home.path());
        write_trust(
            home.path(),
            &format!(
                "{{{}: false}}",
                serde_json::to_string(&canonical(&project)).expect("key")
            ),
        );
        let report = report_in(&project, home.path(), Some(&[]));
        let trust = section(&report, "Project trust");
        assert!(
            trust[0].starts_with("WARN project not trusted"),
            "{trust:?}"
        );
        assert!(!report.failed, "{:?}", report.lines);
    }

    #[test]
    fn given_trusted_project_when_doctor_runs_then_trust_passes() {
        let home = tempfile::tempdir().expect("home");
        let project = project_with_config(home.path());
        write_trust(
            home.path(),
            &format!(
                "{{{}: true}}",
                serde_json::to_string(&canonical(&project)).expect("key")
            ),
        );
        let report = report_in(&project, home.path(), Some(&[]));
        let trust = section(&report, "Project trust");
        assert!(trust[0].starts_with("PASS project trusted"), "{trust:?}");
    }

    #[test]
    fn given_invalid_trust_store_when_doctor_runs_then_trust_warns() {
        let home = tempfile::tempdir().expect("home");
        let project = project_with_config(home.path());
        write_trust(home.path(), "[1, 2");
        let report = report_in(&project, home.path(), Some(&[]));
        let trust = section(&report, "Project trust");
        assert!(trust[0].starts_with("WARN "), "{trust:?}");
        assert!(!report.failed);
    }

    fn write_auth(home: &Path, content: &str) {
        let agent = home.join("agent");
        std::fs::create_dir_all(&agent).expect("agent dir");
        std::fs::write(agent.join("auth.json"), content).expect("auth store");
    }

    #[test]
    fn given_no_auth_file_when_doctor_runs_then_credentials_pass() {
        let home = tempfile::tempdir().expect("home");
        let report = report_in(home.path(), home.path(), Some(&[]));
        let credentials = section(&report, "Credentials");
        assert!(credentials[0].starts_with("PASS "), "{credentials:?}");
    }

    #[test]
    fn given_broken_auth_file_when_doctor_runs_then_credentials_fail_without_content() {
        let home = tempfile::tempdir().expect("home");
        write_auth(home.path(), "{not json sk-secret-value");
        let report = report_in(home.path(), home.path(), Some(&[]));
        let credentials = section(&report, "Credentials");
        assert!(credentials[0].starts_with("FAIL "), "{credentials:?}");
        assert!(report.failed);
        assert!(
            !report.lines.join("\n").contains("sk-secret-value"),
            "{:?}",
            report.lines
        );
    }

    #[test]
    fn given_two_stored_providers_when_doctor_runs_then_credentials_pass_with_count() {
        let home = tempfile::tempdir().expect("home");
        write_auth(
            home.path(),
            r#"{"alpha":{"type":"api_key","key":"a"},"beta":{"type":"api_key","key":"b"}}"#,
        );
        let report = report_in(home.path(), home.path(), Some(&[]));
        let credentials = section(&report, "Credentials");
        assert!(credentials[0].starts_with("PASS "), "{credentials:?}");
        assert!(credentials[0].contains("2 providers"), "{credentials:?}");
    }

    fn write_user_config(home: &Path, content: &str) {
        std::fs::create_dir_all(home.join(".omo")).expect("user dir");
        std::fs::write(home.join(".omo/omo.jsonc"), content).expect("user config");
    }

    /// A user configuration that disables every built-in category except the `kept` ones (name
    /// and definition) and also names a disabled category `off`.
    fn categories_config(kept: &[(&str, serde_json::Value)]) -> String {
        let mut categories = serde_json::Map::new();
        for builtin in maho_task::models::BUILTIN_CATEGORIES {
            categories.insert(
                builtin.name.to_owned(),
                serde_json::json!({"disable": true}),
            );
        }
        for (name, definition) in kept {
            categories.insert((*name).to_owned(), definition.clone());
        }
        categories.insert(
            "off".to_owned(),
            serde_json::json!({"model": "openai/none", "disable": true}),
        );
        serde_json::json!({ "categories": categories }).to_string()
    }

    #[test]
    fn given_category_on_available_model_when_doctor_runs_then_categories_pass() {
        let home = tempfile::tempdir().expect("home");
        write_user_config(
            home.path(),
            &categories_config(&[("quick", serde_json::json!({"model": "openai/gpt-x"}))]),
        );
        let available = vec!["openai/gpt-x".to_owned()];
        let report = report_in(home.path(), home.path(), Some(&available));
        let categories = section(&report, "Task categories");
        assert_eq!(categories.len(), 1, "{categories:?}");
        assert!(categories[0].starts_with("PASS "), "{categories:?}");
        assert!(categories[0].contains("all 1 usable"), "{categories:?}");
    }

    #[test]
    fn given_no_available_models_when_doctor_runs_then_category_warns_with_pin_key() {
        let home = tempfile::tempdir().expect("home");
        write_user_config(
            home.path(),
            &categories_config(&[("quick", serde_json::json!({"model": "openai/gpt-x"}))]),
        );
        let report = report_in(home.path(), home.path(), Some(&[]));
        let categories = section(&report, "Task categories");
        assert!(categories[0].starts_with("WARN "), "{categories:?}");
        assert!(categories[0].contains("0 of 1"), "{categories:?}");
        assert!(
            categories
                .iter()
                .any(|line| line.contains("quick") && line.contains("categories.quick.model")),
            "{categories:?}"
        );
        assert!(!categories.iter().any(|line| line.contains("category off")));
    }

    #[test]
    fn given_model_only_on_unlisted_provider_when_doctor_runs_then_names_opt_in() {
        let lines = category_problem(
            "quick",
            &["openai/gpt-x".to_owned()],
            &["gateway/gpt-x".to_owned()],
        );
        assert!(lines.contains("gateway"), "{lines}");
        assert!(
            lines.contains("categories.quick.model = \"gateway/gpt-x\""),
            "{lines}"
        );
    }

    #[test]
    fn given_no_categories_when_doctor_runs_then_categories_pass() {
        let home = tempfile::tempdir().expect("home");
        write_user_config(home.path(), &categories_config(&[]));
        let report = report_in(home.path(), home.path(), Some(&[]));
        let categories = section(&report, "Task categories");
        assert!(categories[0].starts_with("PASS "), "{categories:?}");
    }

    #[test]
    fn given_default_configuration_when_no_model_is_available_then_builtin_categories_warn() {
        let home = tempfile::tempdir().expect("home");
        let report = report_in(home.path(), home.path(), Some(&[]));
        let categories = section(&report, "Task categories");
        let total = maho_task::models::BUILTIN_CATEGORIES.len();
        assert!(categories[0].starts_with("WARN "), "{categories:?}");
        assert!(
            categories[0].contains(&format!("0 of {total}")),
            "{categories:?}"
        );
        assert!(
            categories
                .iter()
                .any(|line| line.contains("category quick")
                    && line.contains("categories.quick.model")),
            "{categories:?}"
        );
    }

    #[test]
    fn given_provider_problem_when_doctor_runs_then_it_is_named() {
        let home = tempfile::tempdir().expect("home");
        let mut inputs = inputs(&home.path().join("agent"));
        inputs.provider_problems = vec!["Provider \"gw\": bad base URL".to_owned()];
        let report = build_report_with(home.path(), &env_for(home.path()), Some(&[]), &inputs);
        let categories = section(&report, "Task categories");
        assert!(
            categories
                .iter()
                .any(|line| line.starts_with("WARN ") && line.contains("gw")),
            "{categories:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn given_override_program_when_doctor_runs_then_ast_grep_passes_with_path() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("dir");
        let program = dir.path().join("fake-sg");
        std::fs::write(&program, "#!/bin/sh\necho 'ast-grep 0.30.0'\n").expect("program");
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let toolchain = Toolchain {
            override_path: Some(program.to_string_lossy().into_owned()),
            platform: "linux".to_owned(),
            arch: "x64".to_owned(),
            ..Toolchain::default()
        };
        let lines = ast_grep_lines(&toolchain);
        assert!(lines[0].starts_with("PASS "), "{lines:?}");
        assert!(
            lines[0].contains(&program.to_string_lossy().into_owned()),
            "{lines:?}"
        );
    }

    #[test]
    fn given_empty_toolchain_when_doctor_runs_then_ast_grep_warns_with_hints() {
        let home = tempfile::tempdir().expect("home");
        let report = report_in(home.path(), home.path(), Some(&[]));
        let ast_grep = section(&report, "ast-grep");
        assert!(ast_grep[0].starts_with("WARN "), "{ast_grep:?}");
        assert!(ast_grep[0].contains("OMO_AST_GREP_SG_PATH"), "{ast_grep:?}");
        assert!(ast_grep.len() > 1, "install hints follow: {ast_grep:?}");
        assert!(!report.failed);
    }
}
