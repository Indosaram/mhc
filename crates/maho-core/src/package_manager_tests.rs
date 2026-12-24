use super::*;
use crate::settings_manager::InMemorySettingsStorage;
use serde_json::json;
use std::sync::Mutex;

#[derive(Default)]
struct FakeRunner {
    commands: Mutex<Vec<PackageCommand>>,
    fail: bool,
    latest: Option<String>,
    global_root: Option<String>,
    /// How `setfattr` and `xattr` fail.
    attribute_error: Option<fn() -> PackageManagerError>,
}

impl FakeRunner {
    fn execute(&self, command: PackageCommand) -> PackageResult<String> {
        self.commands
            .lock()
            .expect("commands")
            .push(command.clone());
        if self.fail {
            return Err(PackageManagerError::Message("fake failure".into()));
        }
        if let Some(error) = self.attribute_error
            && (command.program == "setfattr" || command.program == "xattr")
        {
            return Err(error());
        }
        let args = &command.args;
        if args.first().is_some_and(|arg| arg == "clone") {
            let target = args.last().expect("clone target");
            std::fs::create_dir_all(join_path(target, "prompts"))?;
            std::fs::write(join_path(target, "prompts/git.md"), "git prompt")?;
        }
        if args.first().is_some_and(|arg| arg == "view") {
            return Ok(self.latest.clone().unwrap_or_else(|| "\"2.0.0\"".into()));
        }
        if args.first().is_some_and(|arg| arg == "root") {
            return Ok(self.global_root.clone().unwrap_or_default());
        }
        if args.first().is_some_and(|arg| arg == "rev-parse") {
            return Ok(if args.get(1).is_some_and(|arg| arg == "--abbrev-ref") {
                "origin/main"
            } else {
                "same-head"
            }
            .into());
        }
        if args.first().is_some_and(|arg| arg == "install")
            && let Some(offset) = args
                .iter()
                .position(|arg| arg == "--prefix" || arg == "--cwd")
        {
            let root = &args[offset + 1];
            for spec in &args[1..offset] {
                if let ParsedSource::Npm { name, version, .. } =
                    parse_source(&format!("npm:{spec}"))
                {
                    let path = join_path(root, &format!("node_modules/{name}"));
                    std::fs::create_dir_all(join_path(&path, "prompts"))?;
                    let version = version
                        .filter(|version| parse_version(version).is_some())
                        .unwrap_or_else(|| "2.0.0".into());
                    std::fs::write(
                        join_path(&path, "package.json"),
                        json!({"version":version}).to_string(),
                    )?;
                    std::fs::write(join_path(&path, "prompts/npm.md"), "npm prompt")?;
                }
            }
        }
        if args.first().is_some_and(|arg| arg == "uninstall")
            && let Some(offset) = args
                .iter()
                .position(|arg| arg == "--prefix" || arg == "--cwd")
        {
            remove_dir_if_exists(&join_path(
                &args[offset + 1],
                &format!("node_modules/{}", args[1]),
            ))?;
        }
        Ok(String::new())
    }

    fn calls(&self) -> Vec<PackageCommand> {
        self.commands
            .lock()
            .expect("commands")
            .iter()
            .filter(|command| command.program != "setfattr" && command.program != "xattr")
            .cloned()
            .collect()
    }
}

#[async_trait::async_trait]
impl PackageProcessRunner for FakeRunner {
    async fn run(&self, command: PackageCommand) -> PackageResult<String> {
        self.execute(command)
    }
    fn run_sync(&self, command: PackageCommand) -> PackageResult<String> {
        self.execute(command)
    }
}

fn settings(trusted: bool) -> SettingsManager {
    SettingsManager::from_storage(Box::new(InMemorySettingsStorage::default()), trusted)
}

fn manager<'a>(
    dir: &tempfile::TempDir,
    settings: &'a mut SettingsManager,
    runner: Arc<FakeRunner>,
) -> DefaultPackageManager<'a> {
    let mut manager = DefaultPackageManager::with_runner(
        PackageManagerOptions {
            cwd: &dir.path().to_string_lossy(),
            agent_dir: &dir.path().join("agent").to_string_lossy(),
            settings_manager: settings,
        },
        runner,
    );
    manager.env.clear();
    manager.home_dir = dir.path().join("home").to_string_lossy().into_owned();
    manager
}

fn put(path: &Path, content: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    std::fs::write(path, content).expect("write");
}

fn set_packages(settings: &mut SettingsManager, scope: SettingsScope, packages: Value) {
    let mut values = Settings::new();
    values.insert("packages".into(), packages);
    settings.set(scope, &values).expect("settings");
}

#[tokio::test]
async fn builtin_rows_when_global_overrides_ignore_plain_entries_and_prioritize_exclusions() {
    // Given
    let dir = tempfile::tempdir().expect("tempdir");
    let mut settings = settings(false);
    let mut values = Settings::new();
    values.insert(
        "extensions".into(),
        json!([
            "missing.ts",
            "!builtin:*",
            "+builtin:mcp",
            "-builtin:mcp",
            "+builtin:hooks"
        ]),
    );
    settings
        .set(SettingsScope::Global, &values)
        .expect("settings");
    let manager = manager(&dir, &mut settings, Arc::new(FakeRunner::default()))
        .with_builtin_extensions(&["mcp", "hooks", "goal"]);
    // When
    let paths = manager.resolve(None).await.expect("resolve");
    // Then
    let rows: Vec<_> = paths
        .extensions
        .iter()
        .filter(|row| row.metadata.source == "builtin")
        .collect();
    assert_eq!(
        rows.iter()
            .map(|row| (row.path.as_str(), row.enabled, row.metadata.scope))
            .collect::<Vec<_>>(),
        vec![
            ("builtin:mcp", false, SourceScope::User),
            ("builtin:hooks", true, SourceScope::User),
            ("builtin:goal", false, SourceScope::User)
        ]
    );
    assert!(rows.iter().all(
        |row| row.metadata.origin == SourceOrigin::TopLevel && row.metadata.base_dir.is_none()
    ));
}

#[tokio::test]
async fn builtin_rows_when_project_overrides_apply_in_order_and_unmatched_rows_inherit() {
    // Given
    let dir = tempfile::tempdir().expect("tempdir");
    let mut settings = settings(true);
    let mut values = Settings::new();
    values.insert(
        "extensions".into(),
        json!(["-builtin:mcp", "-builtin:goal"]),
    );
    settings
        .set(SettingsScope::Global, &values)
        .expect("settings");
    values.insert(
        "extensions".into(),
        json!([
            "builtin:goal",
            "-builtin:mcp",
            "+builtin:mcp",
            "!builtin:hooks"
        ]),
    );
    settings
        .set(SettingsScope::Project, &values)
        .expect("settings");
    let manager = manager(&dir, &mut settings, Arc::new(FakeRunner::default()))
        .with_builtin_extensions(&["mcp", "hooks", "goal"]);
    // When
    let paths = manager.resolve(None).await.expect("resolve");
    // Then
    for (name, enabled, scope) in [
        ("mcp", true, SourceScope::Project),
        ("hooks", false, SourceScope::Project),
        ("goal", false, SourceScope::User),
    ] {
        let row = paths
            .extensions
            .iter()
            .find(|row| row.path == format!("builtin:{name}"))
            .expect("builtin row");
        assert_eq!((row.enabled, row.metadata.scope), (enabled, scope));
    }
}

#[tokio::test]
async fn builtin_rows_when_project_is_untrusted_ignore_project_overrides() {
    // Given
    let dir = tempfile::tempdir().expect("tempdir");
    let storage = InMemorySettingsStorage::default();
    crate::settings_manager::SettingsStorage::with_lock(
        &storage,
        SettingsScope::Project,
        &mut |_| Some(json!({"extensions":["-builtin:mcp"]}).to_string()),
    )
    .expect("seed project settings");
    let mut settings = SettingsManager::from_storage(Box::new(storage), false);
    let manager = manager(&dir, &mut settings, Arc::new(FakeRunner::default()))
        .with_builtin_extensions(&["mcp"]);
    // When
    let paths = manager.resolve(None).await.expect("resolve");
    // Then
    let row = paths
        .extensions
        .iter()
        .find(|row| row.path == "builtin:mcp")
        .expect("builtin row");
    assert_eq!((row.enabled, row.metadata.scope), (true, SourceScope::User));
}

#[tokio::test]
async fn fake_runner_models_install_and_uninstall_storage() {
    // Given
    let dir = tempfile::tempdir().expect("tempdir");
    let runner = FakeRunner::default();
    let root = dir.path().to_string_lossy().into_owned();
    let command = PackageCommand {
        program: "npm".into(),
        args: vec![
            "install".into(),
            "demo@1.0.0".into(),
            "--prefix".into(),
            root.clone(),
        ],
        cwd: None,
        capture: false,
        timeout_ms: None,
        env: Default::default(),
    };
    // When
    runner.run(command).await.expect("install");
    // Then
    assert!(
        Path::new(&root)
            .join("node_modules/demo/package.json")
            .exists()
    );
}

#[tokio::test]
async fn npm_install_persists_in_callers_settings_and_emits_progress() {
    // Given
    let dir = tempfile::tempdir().expect("tempdir");
    let mut settings = settings(true);
    let runner = Arc::new(FakeRunner::default());
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut manager = manager(&dir, &mut settings, runner.clone());
    let sink = events.clone();
    manager.set_progress_callback(Some(Arc::new(move |event| {
        sink.lock().expect("events").push(event)
    })));
    // When
    manager
        .install_and_persist("npm:@scope/demo@1.0.0", None)
        .await
        .expect("install");
    // Then
    assert_eq!(
        manager.settings_manager.get_global()["packages"],
        json!(["npm:@scope/demo@1.0.0"])
    );
    assert!(
        manager
            .get_installed_path("npm:@scope/demo", InstalledSourceScope::User)
            .expect("path")
            .is_some()
    );
    let events = events.lock().expect("events");
    assert_eq!(
        events
            .iter()
            .map(|event| event.event_type)
            .collect::<Vec<_>>(),
        vec![ProgressEventType::Start, ProgressEventType::Complete]
    );
    assert_eq!(
        runner.calls()[0].args.last().expect("arg"),
        "--legacy-peer-deps"
    );
}

#[tokio::test]
async fn failed_install_does_not_persist_and_emits_error() {
    // Given
    let dir = tempfile::tempdir().expect("tempdir");
    let mut settings = settings(true);
    let runner = Arc::new(FakeRunner {
        fail: true,
        ..Default::default()
    });
    let mut manager = manager(&dir, &mut settings, runner);
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    manager.set_progress_callback(Some(Arc::new(move |event| {
        sink.lock().expect("events").push(event)
    })));
    // When
    let result = manager.install_and_persist("npm:demo", None).await;
    // Then
    assert!(result.is_err());
    assert!(manager.packages(SourceScope::User).is_empty());
    assert_eq!(
        events
            .lock()
            .expect("events")
            .last()
            .expect("event")
            .event_type,
        ProgressEventType::Error
    );
}

#[tokio::test]
async fn remove_and_persist_uninstalls_and_removes_identity() {
    // Given
    let dir = tempfile::tempdir().expect("tempdir");
    let mut settings = settings(true);
    set_packages(
        &mut settings,
        SettingsScope::Global,
        json!([{"source":"npm:demo@1.0.0","prompts":[]}]),
    );
    put(
        &dir.path().join("agent/npm/node_modules/demo/package.json"),
        "{}",
    );
    let runner = Arc::new(FakeRunner::default());
    let mut manager = manager(&dir, &mut settings, runner);
    // When
    let changed = manager
        .remove_and_persist("npm:demo", None)
        .await
        .expect("remove");
    // Then
    assert!(changed);
    assert!(manager.packages(SourceScope::User).is_empty());
    assert!(!dir.path().join("agent/npm/node_modules/demo").exists());
}

#[test]
fn replacing_source_keeps_filtered_record_and_normalizes_local_paths() {
    // Given
    let dir = tempfile::tempdir().expect("tempdir");
    let mut settings = settings(true);
    set_packages(
        &mut settings,
        SettingsScope::Global,
        json!([{"source":"npm:demo@1.0.0","prompts":["keep.md"],"autoload":false}]),
    );
    let mut manager = manager(&dir, &mut settings, Arc::new(FakeRunner::default()));
    // When
    let changed = manager
        .add_source_to_settings("npm:demo@2.0.0", None)
        .expect("persist");
    // Then
    assert!(changed);
    assert_eq!(
        manager.packages(SourceScope::User),
        vec![json!({"source":"npm:demo@2.0.0","prompts":["keep.md"],"autoload":false})]
    );
}

#[test]
fn local_source_is_persisted_relative_to_project_configuration() {
    // Given
    let dir = tempfile::tempdir().expect("tempdir");
    let mut settings = settings(true);
    let mut manager = manager(&dir, &mut settings, Arc::new(FakeRunner::default()));
    // When
    manager
        .add_source_to_settings("./resources", Some(PackageOptions { local: true }))
        .expect("persist");
    // Then
    assert_eq!(
        manager.packages(SourceScope::Project),
        vec![json!("../resources")]
    );
}

#[tokio::test]
async fn untrusted_project_install_never_executes_runner() {
    // Given
    let dir = tempfile::tempdir().expect("tempdir");
    let mut settings = settings(false);
    let runner = Arc::new(FakeRunner::default());
    let manager = manager(&dir, &mut settings, runner.clone());
    // When
    let result = manager
        .install("npm:demo", Some(PackageOptions { local: true }))
        .await;
    // Then
    assert!(result.is_err());
    assert!(runner.calls().is_empty());
}

#[tokio::test]
async fn missing_source_skip_does_not_install() {
    // Given
    let dir = tempfile::tempdir().expect("tempdir");
    let mut settings = settings(true);
    set_packages(
        &mut settings,
        SettingsScope::Global,
        json!(["git:github.com/user/repo"]),
    );
    let runner = Arc::new(FakeRunner::default());
    let manager = manager(&dir, &mut settings, runner.clone());
    let callback: &MissingSourceCallback = &|_| Box::pin(async { MissingSourceAction::Skip });
    // When
    let paths = manager.resolve(Some(callback)).await.expect("resolve");
    // Then
    assert!(paths.prompts.is_empty());
    assert!(runner.calls().is_empty());
}

#[tokio::test]
async fn missing_source_error_does_not_install() {
    // Given
    let dir = tempfile::tempdir().expect("tempdir");
    let mut settings = settings(true);
    set_packages(
        &mut settings,
        SettingsScope::Global,
        json!(["git:github.com/user/repo"]),
    );
    let runner = Arc::new(FakeRunner::default());
    let manager = manager(&dir, &mut settings, runner.clone());
    let callback: &MissingSourceCallback = &|_| Box::pin(async { MissingSourceAction::Error });
    // When
    let result = manager.resolve(Some(callback)).await;
    // Then
    assert!(result.is_err());
    assert!(runner.calls().is_empty());
}

#[tokio::test]
async fn missing_source_install_discovers_real_fake_installed_resources() {
    // Given
    let dir = tempfile::tempdir().expect("tempdir");
    let mut settings = settings(true);
    set_packages(
        &mut settings,
        SettingsScope::Global,
        json!(["npm:demo@1.0.0"]),
    );
    let runner = Arc::new(FakeRunner::default());
    let manager = manager(&dir, &mut settings, runner.clone());
    let callback: &MissingSourceCallback = &|_| Box::pin(async { MissingSourceAction::Install });
    // When
    let paths = manager.resolve(Some(callback)).await.expect("resolve");
    // Then
    assert_eq!(paths.prompts.len(), 1);
    assert!(
        paths.prompts[0]
            .path
            .replace('\\', "/")
            .ends_with("prompts/npm.md")
    );
    assert!(
        runner
            .calls()
            .iter()
            .any(|command| command.args.first().is_some_and(|arg| arg == "install"))
    );
}

#[tokio::test]
async fn offline_resolution_does_not_invoke_missing_callback() {
    // Given
    let dir = tempfile::tempdir().expect("tempdir");
    let mut settings = settings(true);
    set_packages(
        &mut settings,
        SettingsScope::Global,
        json!(["git:github.com/user/repo"]),
    );
    let runner = Arc::new(FakeRunner::default());
    let mut manager = manager(&dir, &mut settings, runner.clone());
    for key in ["MAHO_OFFLINE", "PI_OFFLINE", "SENPI_OFFLINE", "OMO_OFFLINE"] {
        manager.env.insert(key.into(), "yes".into());
    }
    let callback: &MissingSourceCallback = &|_| panic!("offline callback");
    // When
    let paths = manager.resolve(Some(callback)).await.expect("resolve");
    // Then
    assert!(paths.prompts.is_empty());
    assert!(runner.calls().is_empty());
}

#[tokio::test]
async fn package_filter_empty_array_keeps_disabled_resources() {
    // Given
    let dir = tempfile::tempdir().expect("tempdir");
    let mut settings = settings(true);
    put(&dir.path().join("pkg/prompts/a.md"), "a");
    set_packages(
        &mut settings,
        SettingsScope::Global,
        json!([{"source":"../pkg","prompts":[]}]),
    );
    let manager = manager(&dir, &mut settings, Arc::new(FakeRunner::default()));
    // When
    let paths = manager.resolve(None).await.expect("resolve");
    // Then
    assert_eq!(paths.prompts.len(), 1);
    assert!(!paths.prompts[0].enabled);
}

#[tokio::test]
async fn project_autoload_delta_uses_user_checkout_and_preserves_other_resources() {
    // Given
    let dir = tempfile::tempdir().expect("tempdir");
    let mut settings = settings(true);
    put(
        &dir.path().join("agent/npm/node_modules/demo/package.json"),
        r#"{"version":"1.0.0"}"#,
    );
    put(
        &dir.path().join("agent/npm/node_modules/demo/prompts/a.md"),
        "a",
    );
    put(
        &dir.path().join("agent/npm/node_modules/demo/prompts/b.md"),
        "b",
    );
    set_packages(
        &mut settings,
        SettingsScope::Global,
        json!(["npm:demo@1.0.0"]),
    );
    set_packages(
        &mut settings,
        SettingsScope::Project,
        json!([{"source":"npm:demo@2.0.0","autoload":false,"prompts":["-prompts/a.md"]}]),
    );
    let runner = Arc::new(FakeRunner::default());
    let manager = manager(&dir, &mut settings, runner.clone());
    // When
    let paths = manager.resolve(None).await.expect("resolve");
    // Then
    assert_eq!(paths.prompts.len(), 2);
    assert!(
        !paths
            .prompts
            .iter()
            .find(|entry| entry.path.ends_with("a.md"))
            .expect("a")
            .enabled
    );
    assert!(
        paths
            .prompts
            .iter()
            .find(|entry| entry.path.ends_with("b.md"))
            .expect("b")
            .enabled
    );
    assert!(runner.calls().is_empty());
}

#[tokio::test]
async fn temporary_manifest_system_scope_applies_only_to_temporary_sources() {
    // Given
    let dir = tempfile::tempdir().expect("tempdir");
    let mut settings = settings(true);
    put(
        &dir.path().join("pkg/package.json"),
        r#"{"pi":{"system":true,"prompts":["prompts/*.md"]}}"#,
    );
    put(&dir.path().join("pkg/prompts/a.md"), "a");
    let manager = manager(&dir, &mut settings, Arc::new(FakeRunner::default()));
    // When
    let paths = manager
        .resolve_extension_sources(
            &["./pkg".into()],
            Some(ResolveSourcesOptions {
                temporary: true,
                local: false,
            }),
        )
        .await
        .expect("resolve");
    // Then
    assert_eq!(paths.prompts[0].metadata.scope, SourceScope::System);
    assert!(paths.extensions.is_empty());
}

#[tokio::test]
async fn extension_entries_resolve_like_upstream_with_override_patterns() {
    // Given
    let dir = tempfile::tempdir().expect("tempdir");
    let mut settings = settings(true);
    put(&dir.path().join("agent/extensions/a.ts"), "a");
    put(&dir.path().join("agent/extensions/b/index.ts"), "b");
    put(
        &dir.path().join("pkg/package.json"),
        r#"{"pi":{"extensions":["./src/index.ts"]}}"#,
    );
    put(&dir.path().join("pkg/src/index.ts"), "pkg");
    put(&dir.path().join("single.ts"), "single");
    let mut values = Settings::new();
    values.insert("extensions".into(), json!(["-extensions/a.ts"]));
    values.insert(
        "packages".into(),
        json!([{"source":"../pkg","extensions":[]}]),
    );
    settings
        .set(SettingsScope::Global, &values)
        .expect("settings");
    let manager = manager(&dir, &mut settings, Arc::new(FakeRunner::default()));
    // When
    let paths = manager.resolve(None).await.expect("resolve");
    let cli = manager
        .resolve_extension_sources(
            &["./single.ts".into()],
            Some(ResolveSourcesOptions {
                temporary: true,
                local: false,
            }),
        )
        .await
        .expect("cli");
    // Then
    let state = |suffix: &str| {
        paths
            .extensions
            .iter()
            .find(|resource| resource.path.replace('\\', "/").ends_with(suffix))
            .map(|resource| resource.enabled)
    };
    assert_eq!(state("extensions/a.ts"), Some(false));
    assert_eq!(state("extensions/b/index.ts"), Some(true));
    assert_eq!(state("pkg/src/index.ts"), Some(false));
    assert_eq!(cli.extensions.len(), 1);
    assert!(
        cli.extensions[0]
            .path
            .replace('\\', "/")
            .ends_with("single.ts")
    );
    assert!(cli.extensions[0].enabled);
}

#[tokio::test]
async fn git_clone_uses_ref_and_remove_cleans_owned_checkout() {
    // Given
    let dir = tempfile::tempdir().expect("tempdir");
    let mut settings = settings(true);
    let runner = Arc::new(FakeRunner::default());
    let manager = manager(&dir, &mut settings, runner.clone());
    // When
    manager
        .install("git:git@github.com:user/repo@v1", None)
        .await
        .expect("install");
    // Then
    assert_eq!(runner.calls()[0].args[1], "git@github.com:user/repo");
    assert_eq!(runner.calls()[1].args, vec!["checkout", "v1"]);
    assert!(
        dir.path()
            .join("agent/git/github.com/user/repo/prompts/git.md")
            .exists()
    );
}

#[tokio::test]
async fn git_remove_cleans_update_marker_and_empty_parents() {
    // Given
    let dir = tempfile::tempdir().expect("tempdir");
    let mut settings = settings(true);
    let target = dir.path().join("agent/git/github.com/user/repo");
    put(&target.join("prompts/a.md"), "a");
    put(
        &target
            .parent()
            .expect("parent")
            .join(".repo.pi-update-incomplete"),
        "",
    );
    let manager = manager(&dir, &mut settings, Arc::new(FakeRunner::default()));
    // When
    manager
        .remove("git:github.com/user/repo", None)
        .await
        .expect("remove");
    // Then
    assert!(!target.exists());
    assert!(!target.parent().expect("parent").exists());
}

#[tokio::test]
async fn pinned_git_update_reconciles_ref_but_same_head_avoids_reset() {
    // Given
    let dir = tempfile::tempdir().expect("tempdir");
    let mut settings = settings(true);
    put(
        &dir.path()
            .join("agent/git/github.com/user/repo/prompts/a.md"),
        "a",
    );
    set_packages(
        &mut settings,
        SettingsScope::Global,
        json!(["git:github.com/user/repo@v2"]),
    );
    let runner = Arc::new(FakeRunner::default());
    let manager = manager(&dir, &mut settings, runner.clone());
    // When
    manager.update(None).await.expect("update");
    // Then
    assert_eq!(runner.calls()[0].args, vec!["fetch", "origin", "v2"]);
    assert!(
        !runner
            .calls()
            .iter()
            .any(|command| command.args.first().is_some_and(|arg| arg == "reset"))
    );
}

#[tokio::test]
async fn update_batches_unpinned_npm_and_skips_exact_versions() {
    // Given
    let dir = tempfile::tempdir().expect("tempdir");
    let mut settings = settings(true);
    set_packages(
        &mut settings,
        SettingsScope::Global,
        json!(["npm:a", "npm:b@^2.0.0", "npm:fixed@1.0.0"]),
    );
    let runner = Arc::new(FakeRunner::default());
    let manager = manager(&dir, &mut settings, runner.clone());
    // When
    manager.update(None).await.expect("update");
    // Then
    let calls = runner.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(&calls[0].args[..3], &["install", "a@latest", "b@^2.0.0"]);
}

#[tokio::test]
async fn update_keeps_installed_newer_version() {
    // Given
    let dir = tempfile::tempdir().expect("tempdir");
    let mut settings = settings(true);
    set_packages(&mut settings, SettingsScope::Global, json!(["npm:demo"]));
    put(
        &dir.path().join("agent/npm/node_modules/demo/package.json"),
        r#"{"version":"3.0.0"}"#,
    );
    let runner = Arc::new(FakeRunner::default());
    let manager = manager(&dir, &mut settings, runner.clone());
    // When
    manager.update(None).await.expect("update");
    // Then
    assert_eq!(runner.calls().len(), 1);
    assert_eq!(runner.calls()[0].args[0], "view");
    assert_eq!(runner.calls()[0].timeout_ms, Some(10_000));
}

#[test]
fn pattern_force_excludes_win_and_skill_directory_matches() {
    // Given
    let path = "/pkg/skills/demo/SKILL.md";
    // When
    let enabled = enabled_by_patterns(
        path,
        &["!**".into(), "+skills/demo".into(), "-skills/demo".into()],
        "/pkg",
    );
    // Then
    assert!(!enabled);
    assert!(pattern_matches(path, "demo", "/pkg", false));
    assert!(!pattern_matches(path, "demo", "/pkg", true));
}

#[test]
fn npm_ranges_preserve_npm_minor_and_exact_behavior() {
    // Given
    let cases = [
        ("1.9.0", "1", true),
        ("2.0.0", "1", false),
        ("1.3.0", "1.2", false),
        ("1.2.9", "1.2", true),
        ("1.3.0", "^1.2.0", true),
        ("2.0.0", ">=1 <2", false),
        ("1.2.0", "latest", true),
    ];
    // When / Then
    for (version, range, expected) in cases {
        assert_eq!(
            npm_matches(version, Some(range)),
            expected,
            "{version} {range}"
        );
    }
}

#[test]
fn git_sources_normalize_identity_and_reject_traversal() {
    // Given
    let sources = [
        "git:git@github.com:user/repo@v1",
        "https://github.com/user/repo.git",
        "ssh://git@github.com/user/repo",
    ];
    // When / Then
    for source in sources {
        let ParsedSource::Git { host, path, .. } = parse_source(source) else {
            panic!("git source");
        };
        assert_eq!(host, "github.com");
        assert_eq!(path, "user/repo");
    }
    assert!(matches!(
        parse_source("github.com/user/repo"),
        ParsedSource::Local(_)
    ));
    assert!(matches!(
        parse_source("git:github.com/user/%2e%2e/repo"),
        ParsedSource::Local(_)
    ));
}

#[test]
fn npm_wrappers_select_package_manager_specific_peer_flags() {
    // Given
    let dir = tempfile::tempdir().expect("tempdir");
    for (command, flags) in [
        (json!(["bun"]), vec!["--cwd", "--omit=peer"]),
        (
            json!(["pnpm"]),
            vec![
                "--prefix",
                "--config.auto-install-peers=false",
                "--config.strict-dep-builds=false",
            ],
        ),
        (
            json!(["wrapper", "--", "npm"]),
            vec!["--prefix", "--legacy-peer-deps"],
        ),
    ] {
        let mut settings = settings(true);
        let mut values = Settings::new();
        values.insert("npmCommand".into(), command);
        settings
            .set(SettingsScope::Global, &values)
            .expect("settings");
        let manager = manager(&dir, &mut settings, Arc::new(FakeRunner::default()));
        // When
        let args = manager
            .npm_install_args(vec!["demo".into()], "/managed")
            .expect("args");
        // Then
        for flag in flags {
            assert!(args.iter().any(|arg| arg == flag));
        }
    }
}

#[test]
fn npm_name_ignores_folder_and_windows_extension_in_any_case() {
    for (command, expected) in [
        ("C:\\x\\NPM.CMD", "npm"),
        ("C:/tools/Pnpm.Exe", "pnpm"),
        ("/usr/local/bin/bun", "bun"),
        ("npm", "npm"),
    ] {
        assert_eq!(
            DefaultPackageManager::npm_name(&[command.to_owned()]),
            expected,
            "{command}"
        );
    }
}

fn install_command(program: &str, path: &Path) -> PackageCommand {
    PackageCommand {
        program: program.into(),
        args: vec!["install".into(), "@scope/demo@^1.2".into()],
        cwd: None,
        capture: true,
        timeout_ms: None,
        // The spelling Windows uses, which must win over the inherited PATH.
        env: [("Path".to_owned(), path.to_string_lossy().into_owned())].into(),
    }
}

#[test]
fn package_program_finds_npm_cmd_with_the_commands_own_path_and_directory() {
    // Given: npm writes an extensionless script next to npm.cmd.
    let dir = tempfile::tempdir().expect("tempdir");
    let bin = dir.path().join("bin");
    put(&bin.join("npm"), "#!/bin/sh");
    put(&bin.join("npm.cmd"), "@echo off");
    let mut relative = install_command("bin/npm", Path::new(""));
    relative.cwd = Some(dir.path().to_string_lossy().into_owned());
    // When / Then
    for command in [install_command("npm", &bin), relative] {
        assert_eq!(
            PathBuf::from(package_program(&command, true)),
            bin.join("npm.cmd")
        );
        assert_eq!(package_program(&command, false), command.program.as_str());
    }
}

#[cfg(windows)]
#[tokio::test]
async fn system_runner_runs_npm_cmd_and_keeps_the_version_range() {
    // Given
    let bin = tempfile::tempdir().expect("tempdir");
    put(&bin.path().join("npm"), "#!/bin/sh");
    put(&bin.path().join("npm.cmd"), "@echo off\r\necho npm %*\r\n");
    let command = install_command("npm", bin.path());
    // When
    let outputs = [
        SystemPackageProcessRunner.run(command.clone()).await,
        SystemPackageProcessRunner.run_sync(command),
    ];
    // Then
    for output in outputs {
        let output = output.expect("npm.cmd runs");
        assert!(output.starts_with("npm "), "{output}");
        assert!(output.contains("@scope/demo@^1.2"), "{output}");
    }
}

#[tokio::test]
async fn system_runner_names_a_missing_program() {
    // Given
    let empty = tempfile::tempdir().expect("tempdir");
    let command = install_command("maho-missing-npm", empty.path());
    // When
    let errors = [
        SystemPackageProcessRunner.run(command.clone()).await,
        SystemPackageProcessRunner.run_sync(command),
    ];
    // Then
    for error in errors {
        let error = error.expect_err("the program does not exist");
        assert!(
            error
                .to_string()
                .starts_with("Could not run maho-missing-npm: "),
            "{error}"
        );
        assert!(attributes_unavailable(&error), "{error}");
    }
}

#[tokio::test]
async fn a_missing_npm_or_git_says_what_to_install() {
    // Given a PATH without programs.
    let empty = tempfile::tempdir().expect("tempdir");
    let mut npm = install_command("npm", empty.path());
    npm.env = [(
        "PATH".to_owned(),
        empty.path().to_string_lossy().into_owned(),
    )]
    .into();
    // When npm is run.
    let errors = [
        SystemPackageProcessRunner.run(npm.clone()).await,
        SystemPackageProcessRunner.run_sync(npm.clone()),
    ];
    // Then the error names it and what to install.
    for error in errors {
        let error = error.expect_err("npm is not there").to_string();
        assert!(error.starts_with("Could not run npm: "), "{error}");
        assert!(error.contains("https://nodejs.org"), "{error}");
    }
    let not_found = || std::io::Error::from(std::io::ErrorKind::NotFound);
    let git = install_command("git", empty.path());
    let error = run_error(&git, not_found()).to_string();
    assert!(error.contains("https://git-scm.com"), "{error}");
    // A missing working folder and any other failure are not a missing program.
    npm.cwd = Some(empty.path().join("gone").to_string_lossy().into_owned());
    let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
    for error in [run_error(&npm, not_found()), run_error(&git, denied)] {
        assert!(!error.to_string().contains("Install"), "{error}");
    }
}

#[tokio::test]
async fn install_warns_about_cloud_sync_only_when_marking_should_have_worked() {
    let cases: [(fn() -> PackageManagerError, bool); 3] = [
        (
            || std::io::Error::from(std::io::ErrorKind::NotFound).into(),
            false,
        ),
        (
            || {
                PackageManagerError::Message(
                    "setfattr failed with exit status: 1: setfattr: npm: Operation not supported"
                        .into(),
                )
            },
            false,
        ),
        (
            || {
                PackageManagerError::Message(
                    "setfattr failed with exit status: 1: setfattr: npm: Permission denied".into(),
                )
            },
            true,
        ),
    ];
    for (attribute_error, warns) in cases {
        // Given
        let dir = tempfile::tempdir().expect("tempdir");
        let mut settings = settings(true);
        let runner = Arc::new(FakeRunner {
            attribute_error: Some(attribute_error),
            ..Default::default()
        });
        let manager = manager(&dir, &mut settings, runner);
        // When
        manager.install("npm:demo", None).await.expect("install");
        let warnings = manager
            .exclude_from_cloud_sync(&dir.path().to_string_lossy())
            .await;
        // Then: Windows has nothing to mark.
        assert_eq!(!warnings.is_empty(), warns && cfg!(unix), "{warnings:?}");
    }
}

#[derive(Default)]
struct ConcurrentGitRunner {
    arrived: std::sync::atomic::AtomicUsize,
    barrier: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl PackageProcessRunner for ConcurrentGitRunner {
    async fn run(&self, command: PackageCommand) -> PackageResult<String> {
        if command.args.first().is_some_and(|arg| arg == "clone") {
            let notification = self.barrier.notified();
            tokio::pin!(notification);
            notification.as_mut().enable();
            if self
                .arrived
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1
                == 4
            {
                self.barrier.notify_waiters();
            } else {
                tokio::time::timeout(std::time::Duration::from_secs(1), notification)
                    .await
                    .map_err(|_| {
                        PackageManagerError::Message("git updates did not overlap".into())
                    })?;
            }
            std::fs::create_dir_all(command.args.last().expect("target"))?;
        }
        Ok(String::new())
    }
    fn run_sync(&self, _: PackageCommand) -> PackageResult<String> {
        Ok(String::new())
    }
}

#[tokio::test]
async fn git_updates_start_four_operations_before_waiting_for_completion() {
    // Given
    let dir = tempfile::tempdir().expect("tempdir");
    let mut settings = settings(true);
    set_packages(
        &mut settings,
        SettingsScope::Global,
        json!([
            "git:github.com/u/a",
            "git:github.com/u/b",
            "git:github.com/u/c",
            "git:github.com/u/d"
        ]),
    );
    let runner = Arc::new(ConcurrentGitRunner::default());
    let mut manager = DefaultPackageManager::with_runner(
        PackageManagerOptions {
            cwd: &dir.path().to_string_lossy(),
            agent_dir: &dir.path().join("agent").to_string_lossy(),
            settings_manager: &mut settings,
        },
        runner.clone(),
    );
    manager.env.clear();
    // When
    manager.update(None).await.expect("update");
    // Then
    assert_eq!(runner.arrived.load(std::sync::atomic::Ordering::SeqCst), 4);
}

#[tokio::test]
async fn manifest_overrides_cannot_reenable_manifest_excluded_paths() {
    // Given
    let dir = tempfile::tempdir().expect("tempdir");
    let mut settings = settings(true);
    put(
        &dir.path().join("pkg/package.json"),
        r#"{"pi":{"prompts":["prompts/*.md","!prompts/drop.md"]}}"#,
    );
    put(&dir.path().join("pkg/prompts/keep.md"), "keep");
    put(&dir.path().join("pkg/prompts/drop.md"), "drop");
    set_packages(
        &mut settings,
        SettingsScope::Global,
        json!([{"source":"../pkg","prompts":["+prompts/drop.md","+prompts/keep.md"]}]),
    );
    let manager = manager(&dir, &mut settings, Arc::new(FakeRunner::default()));
    // When
    let paths = manager.resolve(None).await.expect("resolve");
    // Then
    assert_eq!(paths.prompts.len(), 1);
    assert!(paths.prompts[0].path.ends_with("keep.md"));
}

#[tokio::test]
async fn installed_manifest_cannot_upgrade_user_scope_to_system() {
    // Given
    let dir = tempfile::tempdir().expect("tempdir");
    let mut settings = settings(true);
    put(
        &dir.path().join("pkg/package.json"),
        r#"{"pi":{"system":true,"themes":["themes/a.json"]}}"#,
    );
    put(&dir.path().join("pkg/themes/a.json"), "{}");
    set_packages(&mut settings, SettingsScope::Global, json!(["../pkg"]));
    let manager = manager(&dir, &mut settings, Arc::new(FakeRunner::default()));
    // When
    let paths = manager.resolve(None).await.expect("resolve");
    // Then
    assert_eq!(paths.themes[0].metadata.scope, SourceScope::User);
}

#[tokio::test]
async fn untrusted_project_skips_current_config_but_keeps_user_discovery() {
    // Given
    let dir = tempfile::tempdir().expect("tempdir");
    let mut settings = settings(false);
    put(
        &dir.path()
            .join(crate::config::config_dir_name())
            .join("prompts/project.md"),
        "project",
    );
    put(&dir.path().join("agent/prompts/user.md"), "user");
    let manager = manager(&dir, &mut settings, Arc::new(FakeRunner::default()));
    // When
    let paths = manager.resolve(None).await.expect("resolve");
    // Then
    assert_eq!(paths.prompts.len(), 1);
    assert_eq!(paths.prompts[0].metadata.scope, SourceScope::User);
}

#[tokio::test]
async fn untrusted_project_skips_legacy_pi_resources_but_a_trusted_one_keeps_them() {
    for trusted in [false, true] {
        // Given one legacy `.pi` resource of every kind in the project
        let dir = tempfile::tempdir().expect("tempdir");
        let mut settings = settings(trusted);
        let pi = dir.path().join(".pi");
        put(&pi.join("extensions/legacy.ts"), "legacy");
        put(
            &pi.join("skills/legacy-skill/SKILL.md"),
            "---\nname: legacy-skill\ndescription: probe\n---\nbody",
        );
        put(&pi.join("prompts/legacy.md"), "legacy prompt");
        put(&pi.join("themes/legacy.json"), "{}");
        put(&pi.join("hooks/legacy.json"), "{}");
        let manager = manager(&dir, &mut settings, Arc::new(FakeRunner::default()));
        // When
        let paths = manager.resolve(None).await.expect("resolve");
        // Then they are found only when the project is trusted
        for (kind, resources) in [
            ("extensions", &paths.extensions),
            ("skills", &paths.skills),
            ("prompts", &paths.prompts),
            ("themes", &paths.themes),
            ("hooks", &paths.hooks),
        ] {
            let legacy: Vec<_> = resources
                .iter()
                .filter(|resource| {
                    Path::new(&resource.path)
                        .components()
                        .any(|part| part.as_os_str() == ".pi")
                })
                .collect();
            assert_eq!(
                legacy.len(),
                usize::from(trusted),
                "{kind} (trusted: {trusted})"
            );
            assert!(
                legacy
                    .iter()
                    .all(|resource| resource.metadata.scope == SourceScope::Project),
                "{kind}"
            );
        }
    }
}

#[tokio::test]
async fn autoload_delta_changes_only_explicitly_matched_resources() {
    // Given
    let dir = tempfile::tempdir().expect("tempdir");
    let mut settings = settings(true);
    put(&dir.path().join("pkg/prompts/a.md"), "a");
    put(&dir.path().join("pkg/prompts/b.md"), "b");
    set_packages(
        &mut settings,
        SettingsScope::Global,
        json!([{"source":"../pkg","autoload":false,"prompts":["+prompts/b.md"]}]),
    );
    let manager = manager(&dir, &mut settings, Arc::new(FakeRunner::default()));
    // When
    let paths = manager.resolve(None).await.expect("resolve");
    // Then
    assert_eq!(paths.prompts.len(), 1);
    assert!(paths.prompts[0].enabled);
    assert!(paths.prompts[0].path.ends_with("b.md"));
}

#[cfg(unix)]
#[tokio::test]
async fn canonical_deduplication_keeps_higher_precedence_resource() {
    // Given
    let dir = tempfile::tempdir().expect("tempdir");
    let mut settings = settings(true);
    let real = dir.path().join("agent/prompts/a.md");
    put(&real, "a");
    let project_dir = dir
        .path()
        .join(crate::config::config_dir_name())
        .join("prompts");
    std::fs::create_dir_all(&project_dir).expect("mkdir");
    std::os::unix::fs::symlink(&real, project_dir.join("alias.md")).expect("symlink");
    let manager = manager(&dir, &mut settings, Arc::new(FakeRunner::default()));
    // When
    let paths = manager.resolve(None).await.expect("resolve");
    // Then
    assert_eq!(paths.prompts.len(), 1);
    assert_eq!(paths.prompts[0].metadata.scope, SourceScope::Project);
}

#[tokio::test]
async fn legacy_global_npm_resources_resolve_without_managed_install() {
    // Given
    let dir = tempfile::tempdir().expect("tempdir");
    let mut settings = settings(true);
    let root = dir.path().join("legacy");
    put(&root.join("demo/package.json"), r#"{"version":"1.0.0"}"#);
    put(&root.join("demo/prompts/a.md"), "a");
    set_packages(
        &mut settings,
        SettingsScope::Global,
        json!(["npm:demo@1.0.0"]),
    );
    let runner = Arc::new(FakeRunner {
        global_root: Some(root.to_string_lossy().into_owned()),
        ..Default::default()
    });
    let manager = manager(&dir, &mut settings, runner.clone());
    // When
    let paths = manager.resolve(None).await.expect("resolve");
    // Then
    assert_eq!(paths.prompts.len(), 1);
    assert_eq!(runner.calls()[0].args, vec!["root", "-g"]);
    assert!(
        !runner
            .calls()
            .iter()
            .any(|command| command.args[0] == "install")
    );
}

#[tokio::test]
async fn explicit_resources_precede_auto_resources_and_extension_files_resolve() {
    // Given
    let dir = tempfile::tempdir().expect("tempdir");
    let mut settings = settings(true);
    put(&dir.path().join("agent/prompts/a.md"), "a");
    put(
        &dir.path().join("agent/extensions/a.ts"),
        "throw new Error()",
    );
    let mut values = Settings::new();
    values.insert("prompts".into(), json!(["prompts/a.md", "-prompts/a.md"]));
    settings
        .set(SettingsScope::Global, &values)
        .expect("settings");
    let manager = manager(&dir, &mut settings, Arc::new(FakeRunner::default()));
    // When
    let paths = manager.resolve(None).await.expect("resolve");
    // Then
    assert_eq!(paths.prompts.len(), 1);
    assert!(!paths.prompts[0].enabled);
    assert_eq!(paths.prompts[0].metadata.source, "local");
    assert_eq!(paths.extensions.len(), 1);
    assert!(paths.extensions[0].enabled);
    assert_eq!(paths.extensions[0].metadata.source, "auto");
}

#[test]
fn npm_partial_comparators_and_prerelease_admission_follow_npm() {
    let cases = [
        ("1.9.0", ">1", false),
        ("2.0.0", ">1", true),
        ("1.2.9", "<=1.2", true),
        ("1.3.0", "<=1.2", false),
        ("2.0.0-alpha", "1 - 2", false),
        ("2.9.0", "1 - 2", true),
        ("1.2.3-alpha.2", ">=1.2.3-alpha.1 <2", true),
        ("1.3.0-alpha", ">=1.2.3-alpha.1 <2", false),
        ("1.2.3+two", "1.2.3+one", true),
        ("1.2.3-alpha.2", "1.2.3-alpha.1", false),
        ("1.2.4", "1.2.3 - 1.2.5", true),
        ("1.2.3-alpha", "*", false),
        ("1.2.3-alpha", "", true),
        ("1.2.3-alpha", "latest", true),
        ("1.0.0", ">*", false),
        ("1.2.9", "=1.2", true),
        ("1.3.0", "=1.2", false),
        ("1.2.9", ">=\t 1.2 <\t2", true),
    ];
    for (version, range, expected) in cases {
        assert_eq!(
            npm_matches(version, Some(range)),
            expected,
            "{version} {range}"
        );
    }
    assert!(parse_version("=1.2.3").is_none());
    assert!(parse_version("v1.2.3").is_some());
}

#[tokio::test]
async fn npm_single_view_version_is_not_range_filtered_or_build_ordered() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut settings = settings(true);
    set_packages(&mut settings, SettingsScope::Global, json!(["npm:pkg@^1"]));
    put(
        &dir.path().join("agent/npm/node_modules/pkg/package.json"),
        r#"{"version":"1.0.0"}"#,
    );
    let runner = Arc::new(FakeRunner {
        latest: Some("\"2.0.0\"".into()),
        ..Default::default()
    });
    let manager = manager(&dir, &mut settings, runner.clone());
    manager.update(None).await.expect("update");
    assert!(
        runner
            .calls()
            .iter()
            .any(|command| command.args.first().is_some_and(|arg| arg == "install"))
    );
    assert!(
        parse_version("1.0.0+a")
            .expect("version")
            .cmp_precedence(&parse_version("1.0.0+z").expect("version"))
            .is_eq()
    );
}

#[test]
fn nested_extglobs_and_hidden_segments_match_minimatch_filters() {
    let cases = [
        ("prompts/a.md", "prompts/@(a|b).md", true),
        ("prompts/c.md", "prompts/@(a|b).md", false),
        ("ab.md", "+(a|b).md", true),
        ("c.md", "*(a|b)c.md", true),
        ("c.md", "?(a|b).md", false),
        ("ab.md", "@(a?(b)|c).md", true),
        ("a.txt", "*.!(md|json)", true),
        ("a.md", "*.!(md|json)", false),
        ("a.md", "@({a,b}|c).md", true),
        ("x/.hidden/a.md", "**/.hidden/*.md", true),
        (".hidden/x/a.md", ".hidden/**/*.md", true),
        ("x/.other/a.md", "**/.hidden/*.md", false),
    ];
    for (path, pattern, expected) in cases {
        assert_eq!(minimatch_path(path, pattern), expected, "{path} {pattern}");
    }
}

#[test]
fn hosted_shorthand_keeps_pinned_clone_url_and_storage_identity() {
    for (source, host, path, repo) in [
        (
            "git:user/repo@v1",
            "github.com",
            "user/repo",
            "https://user/repo",
        ),
        (
            "git:github:user/repo#v1",
            "github.com",
            "user/repo",
            "https://github:user/repo#v1",
        ),
        (
            "git:gitlab:group/sub/repo#v1",
            "gitlab.com",
            "group/sub/repo",
            "https://gitlab:group/sub/repo#v1",
        ),
        (
            "git:bitbucket:user/repo#v1",
            "bitbucket.org",
            "user/repo",
            "https://bitbucket:user/repo#v1",
        ),
        (
            "git:gist:abc#v1",
            "gist.github.com",
            "null/abc",
            "https://gist:abc#v1",
        ),
        (
            "git:sourcehut:~user/repo#v1",
            "git.sr.ht",
            "~user/repo",
            "https://sourcehut:~user/repo#v1",
        ),
    ] {
        let Some(ParsedSource::Git {
            host: actual_host,
            path: actual_path,
            repo: actual_repo,
            reference,
        }) = parse_git_source(source)
        else {
            panic!("git {source}");
        };
        assert_eq!(actual_host, host);
        assert_eq!(actual_path, path);
        assert_eq!(actual_repo, repo);
        assert_eq!(reference.as_deref(), Some("v1"));
    }
    assert!(parse_git_source("user/repo").is_none());
    let Some(ParsedSource::Git {
        path, reference, ..
    }) = parse_git_source("https://github.com/user/repo/tree/main")
    else {
        panic!("tree URL");
    };
    assert_eq!(path, "user/repo");
    assert_eq!(reference.as_deref(), Some("main"));
}

#[cfg(target_os = "linux")]
#[test]
fn live_stdout_takeover_duplicates_stderr_descriptor_without_buffering() {
    use std::process::{Command, Stdio};

    // The Stdio owns its descriptor, so assert the redirection where it lands: spawn a probe that
    // parks on stdin (keeping the pid alive) and read which descriptor the kernel handed it as fd 1.
    fn probe_stdout_target(stdio: Stdio) -> std::path::PathBuf {
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg("read _maho_stdout_probe")
            .stdin(Stdio::piped())
            .stdout(stdio)
            .stderr(Stdio::null())
            .spawn()
            .expect("probe child");
        let target = std::fs::read_link(format!("/proc/{}/fd/1", child.id())).expect("probe fd 1");
        drop(child.stdin.take());
        child.wait().expect("probe exit");
        target
    }

    // Taken-over stdout without capture duplicates the process stderr descriptor.
    let redirected = probe_stdout_target(package_stdout(false, true).expect("stdio"));
    assert_eq!(
        redirected,
        std::fs::read_link("/proc/self/fd/2").expect("stderr")
    );
    // Without takeover the child inherits the process stdout descriptor.
    let inherited = probe_stdout_target(package_stdout(false, false).expect("stdio"));
    assert_eq!(
        inherited,
        std::fs::read_link("/proc/self/fd/1").expect("stdout")
    );
    // Captured stdout is a fresh pipe, never the duplicated stderr descriptor.
    let captured = probe_stdout_target(package_stdout(true, true).expect("stdio"));
    assert!(
        captured.to_string_lossy().starts_with("pipe:"),
        "captured stdout is not a pipe: {captured:?}"
    );
}

#[test]
fn braces_expand_sequences_nested_sets_and_cartesian_products() {
    for (pattern, expected) in [
        ("p{01..05..2}.md", vec!["p01.md", "p03.md", "p05.md"]),
        ("{-02..2..2}", vec!["-02", "000", "002"]),
        ("{5..1..-2}", vec!["5", "3", "1"]),
        ("{a..e..2}", vec!["a", "c", "e"]),
        ("{a,{b,c}}{1,2}", vec!["a1", "a2", "b1", "b2", "c1", "c2"]),
        ("x{{a,b}}y", vec!["x{a}y", "x{b}y"]),
        ("${a,b}{1,2}", vec!["${a,b}1", "${a,b}2"]),
        (r"x\{a,b\}", vec![r"x\{a,b\}"]),
    ] {
        assert_eq!(expand_braces(pattern), expected, "{pattern}");
    }
    assert!(minimatch_path("p03.md", "@(p{01..05..2}|q{a,{b,c}}).md"));
    assert!(minimatch_path("qc.md", "@(p{01..05..2}|q{a,{b,c}}).md"));
    assert!(!minimatch_path("p02.md", "@(p{01..05..2}|q{a,{b,c}}).md"));
}

#[test]
fn hosted_shortcuts_decode_identity_and_reference_before_validation() {
    for source in [
        "git:github:us%65r/r%C3%A9po#feature%2Fx",
        "git:gitlab:us%65r/r%C3%A9po@feature%2Fx",
    ] {
        let Some(ParsedSource::Git {
            path, reference, ..
        }) = parse_git_source(source)
        else {
            panic!("{source}");
        };
        assert_eq!(path, "user/r\u{e9}po");
        assert_eq!(reference.as_deref(), Some("feature/x"));
    }
    for source in [
        "git:github:u/%2e%2e",
        "git:github:u/%252e%252e",
        "git:github:u/%zz",
        "git:github:u/%FF",
        "git:github:u/%00",
    ] {
        assert!(parse_git_source(source).is_none(), "{source}");
    }
}

#[test]
fn hosted_provider_urls_extract_or_fall_back_like_pinned_hosts() {
    for (source, host, path, reference) in [
        (
            "https://www.github.com/us%65r/repo/tree/feature%2Fx",
            "github.com",
            "user/repo",
            Some("feature/x"),
        ),
        (
            "https://bitbucket.org/u/repo/src/main?x=1#v%31",
            "bitbucket.org",
            "u/repo",
            Some("v1"),
        ),
        (
            "https://git.sr.ht/~u/repo/tree/main#v%31",
            "git.sr.ht",
            "~u/repo",
            Some("v1"),
        ),
        (
            "https://gitlab.com/group/sub/r%C3%A9po.git#v%31",
            "gitlab.com",
            "group/sub/r\u{e9}po",
            Some("v1"),
        ),
        (
            "https://gist.github.com/abc#v%31",
            "gist.github.com",
            "null/abc",
            Some("v1"),
        ),
        (
            "https://gist.github.com/u/abc/revision#v%31",
            "gist.github.com",
            "u/abc",
            Some("v1"),
        ),
        (
            "https://github.com/u/repo/issues",
            "github.com",
            "u/repo/issues",
            None,
        ),
        (
            "https://bitbucket.org/u/repo/get/main",
            "bitbucket.org",
            "u/repo/get/main",
            None,
        ),
        (
            "https://gitlab.com/u/repo/-/tree/main",
            "gitlab.com",
            "u/repo/-/tree/main",
            None,
        ),
        (
            "https://git.sr.ht/~u/repo/archive/main",
            "git.sr.ht",
            "~u/repo/archive/main",
            None,
        ),
        (
            "https://gist.github.com/u/abc/raw",
            "gist.github.com",
            "u/abc/raw",
            None,
        ),
    ] {
        let Some(ParsedSource::Git {
            host: actual_host,
            path: actual_path,
            reference: actual_ref,
            ..
        }) = parse_git_source(source)
        else {
            panic!("{source}");
        };
        assert_eq!(actual_host, host);
        assert_eq!(actual_path, path);
        assert_eq!(actual_ref.as_deref(), reference, "{source}");
    }
}
