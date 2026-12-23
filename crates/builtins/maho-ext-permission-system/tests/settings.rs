use maho_core::settings_manager::{
    InMemorySettingsStorage, SettingsManager, SettingsScope, SettingsStorage,
};
use maho_ext_permission_system::{
    config::disabled_narrowed,
    evaluate::evaluate,
    events::PermissionEventEmitter,
    service::{DecisionOptions, PermissionService},
    settings::{
        ApprovalSummary, ResolvedPermissionConfig, effective_approval_summary,
        load_permission_settings, resolve_permission_config,
    },
    settings_load_guard::assert_permission_settings_loaded,
    types::{Action, PermissionPresetName, Rule},
};
use serde_json::json;
fn manager(global: serde_json::Value, project: serde_json::Value) -> SettingsManager {
    let storage = InMemorySettingsStorage::default();
    storage
        .with_lock(SettingsScope::Global, &mut |_| Some(global.to_string()))
        .expect("global");
    storage
        .with_lock(SettingsScope::Project, &mut |_| Some(project.to_string()))
        .expect("project");
    SettingsManager::from_storage(Box::new(storage), true)
}
#[test]
fn default_full_access() {
    let root = tempfile::tempdir().expect("dir");
    let (rules, approved) = load_permission_settings(
        &manager(json!({}), json!({})),
        &[],
        root.path(),
        (root.path(), "/home/user"),
        None,
    )
    .expect("settings");
    assert_eq!(
        evaluate("bash", "rm -rf node_modules", &[&rules]).action,
        Action::Allow
    );
    assert_eq!(
        evaluate("external_directory", "/etc/*", &[&rules]).action,
        Action::Allow
    );
    assert!(approved.is_empty());
}
#[test]
fn explicit_full_access_restores_star_allow() {
    let root = tempfile::tempdir().expect("dir");
    let (rules, _) = load_permission_settings(
        &manager(json!({"permissionPreset":"full-access"}), json!({})),
        &[],
        root.path(),
        (root.path(), "/home/user"),
        None,
    )
    .expect("settings");
    assert_eq!(
        evaluate("external_directory", "/etc/*", &[&rules]).action,
        Action::Allow
    );
    assert_eq!(
        evaluate("credential_file", "/x/auth.json", &[&rules]).action,
        Action::Allow
    );
}
#[test]
fn guarded_name_is_accepted_in_settings() {
    let root = tempfile::tempdir().expect("dir");
    let (rules, _) = load_permission_settings(
        &manager(json!({"permissionPreset":"guarded"}), json!({})),
        &[],
        root.path(),
        (root.path(), "/home/user"),
        None,
    )
    .expect("settings");
    assert_eq!(
        evaluate("external_directory", "/etc/*", &[&rules]).action,
        Action::Ask
    );
}
#[test]
fn explicit_ask() {
    let root = tempfile::tempdir().expect("dir");
    let (rules, _) = load_permission_settings(
        &manager(json!({"permissionPreset":"ask"}), json!({})),
        &[],
        root.path(),
        (root.path(), "/home/user"),
        None,
    )
    .expect("settings");
    assert_eq!(evaluate("bash", "ls", &[&rules]).action, Action::Ask);
}
#[test]
fn auto_preset_loads_as_blanket_ask() {
    let root = tempfile::tempdir().expect("dir");
    let (rules, _) = load_permission_settings(
        &manager(json!({"permissionPreset":"auto"}), json!({})),
        &[],
        root.path(),
        (root.path(), "/home/user"),
        None,
    )
    .expect("settings");
    assert_eq!(
        evaluate("bash", "git status", &[&rules]).action,
        Action::Ask
    );
    assert_eq!(evaluate("read", "README.md", &[&rules]).action, Action::Ask);
}
#[test]
fn a_cli_rule_expands_the_home_directory_like_a_settings_rule() {
    let cli = vec![Rule {
        permission: "read".into(),
        pattern: "~/secret/*".into(),
        action: Action::Deny,
    }];
    let config = resolve(json!({}), json!({}), &cli, true);
    assert_eq!(
        decide(&config, "read", "/home/user/secret/key"),
        Action::Deny
    );
}
#[test]
fn cli_overrides() {
    let root = tempfile::tempdir().expect("dir");
    let cli = vec![Rule {
        permission: "bash".into(),
        pattern: "rm *".into(),
        action: Action::Deny,
    }];
    let (rules, _) = load_permission_settings(
        &manager(json!({"permissionPreset":"read-only"}), json!({})),
        &cli,
        root.path(),
        (root.path(), "/home/user"),
        Some(PermissionPresetName::Workspace),
    )
    .expect("settings");
    assert_eq!(
        evaluate("edit", "src/index.ts", &[&rules]).action,
        Action::Allow
    );
    assert_eq!(
        evaluate("bash", "rm -rf node_modules", &[&rules]).action,
        Action::Deny
    );
}
#[test]
fn scope_precedence() {
    let root = tempfile::tempdir().expect("dir");
    let cli = vec![Rule {
        permission: "bash".into(),
        pattern: "rm *".into(),
        action: Action::Deny,
    }];
    let (rules, _) = load_permission_settings(
        &manager(
            json!({"permissionPreset":"workspace","permission":{"bash":"deny","edit":"deny"}}),
            json!({"permissionPreset":"read-only","permission":{"edit":"allow"}}),
        ),
        &cli,
        root.path(),
        (root.path(), "/home/user"),
        Some(PermissionPresetName::Workspace),
    )
    .expect("settings");
    for (permission, pattern, expected) in [
        ("read", "README.md", Action::Allow),
        ("edit", "src/index.ts", Action::Allow),
        ("bash", "git status", Action::Allow),
        ("bash", "rm -rf node_modules", Action::Deny),
        ("external_directory", "../outside", Action::Ask),
    ] {
        assert_eq!(evaluate(permission, pattern, &[&rules]).action, expected);
    }
}
#[test]
fn invalid_global() {
    let root = tempfile::tempdir().expect("dir");
    assert!(
        load_permission_settings(
            &manager(json!({"permissionPreset":"dangerous"}), json!({})),
            &[],
            root.path(),
            (root.path(), "/home/user"),
            None
        )
        .is_err()
    );
}
#[test]
fn invalid_project() {
    let root = tempfile::tempdir().expect("dir");
    assert!(
        load_permission_settings(
            &manager(json!({}), json!({"permissionPreset":"dangerous"})),
            &[],
            root.path(),
            (root.path(), "/home/user"),
            None
        )
        .is_err()
    );
}
#[test]
fn child_propagation_preset_is_only_the_explicit_non_default_one() {
    use maho_ext_permission_system::settings::explicit_non_default_preset as effective;
    assert_eq!(effective(&manager(json!({}), json!({})), None), None);
    assert_eq!(
        effective(
            &manager(json!({"permissionPreset":"full-access"}), json!({})),
            None
        ),
        None
    );
    assert_eq!(
        effective(
            &manager(json!({"permissionPreset":"guarded"}), json!({})),
            None
        ),
        Some(PermissionPresetName::Guarded)
    );
    assert_eq!(
        effective(
            &manager(
                json!({"permissionPreset":"guarded"}),
                json!({"permissionPreset":"ask"})
            ),
            None
        ),
        Some(PermissionPresetName::Ask)
    );
    assert_eq!(
        effective(
            &manager(json!({"permissionPreset":"guarded"}), json!({})),
            Some(PermissionPresetName::Workspace)
        ),
        Some(PermissionPresetName::Workspace)
    );
    assert_eq!(
        effective(
            &manager(json!({"permissionPreset":"guarded"}), json!({})),
            Some(PermissionPresetName::FullAccess)
        ),
        None
    );
}

fn summary(
    global: serde_json::Value,
    cli: &[Rule],
    preset: Option<PermissionPresetName>,
) -> ApprovalSummary {
    effective_approval_summary(
        &resolve_permission_config(&manager(global, json!({})), cli, "/home/user", preset, true)
            .expect("resolved"),
    )
}
#[test]
fn approval_summary_maps_presets_and_rules() {
    assert_eq!(summary(json!({}), &[], None), ApprovalSummary::Never);
    assert_eq!(
        summary(json!({"permissionPreset":"guarded"}), &[], None),
        ApprovalSummary::OnRequest
    );
    assert_eq!(
        summary(json!({"permissionPreset":"full-access"}), &[], None),
        ApprovalSummary::Never
    );
    assert_eq!(
        summary(json!({"permissionPreset":"read-only"}), &[], None),
        ApprovalSummary::Untrusted
    );
    assert_eq!(
        summary(
            json!({"permissionPreset":"full-access"}),
            &[],
            Some(PermissionPresetName::Ask)
        ),
        ApprovalSummary::Untrusted
    );
    assert_eq!(
        summary(json!({}), &[], Some(PermissionPresetName::FullAccess)),
        ApprovalSummary::Never
    );
}

fn resolve(
    global: serde_json::Value,
    project: serde_json::Value,
    cli: &[Rule],
    project_trusted: bool,
) -> ResolvedPermissionConfig {
    resolve_permission_config(
        &manager(global, project),
        cli,
        "/home/user",
        None,
        project_trusted,
    )
    .expect("resolved")
}
/// The action the session's permission service decides for one call under `config`.
fn decide(config: &ResolvedPermissionConfig, permission: &str, pattern: &str) -> Action {
    PermissionService::new(
        config.rules.clone(),
        Vec::new(),
        PermissionEventEmitter::default(),
    )
    .with_narrow_only(config.narrow_only.clone())
    .decide(permission, pattern, &DecisionOptions::default())
    .action
}
#[test]
fn an_untrusted_project_allow_rule_is_ignored_and_named_while_its_deny_applies() {
    // Given the person's workspace preset and a project that allows webfetch and denies `rm`.
    let project = json!({"permission":{"webfetch":"allow","bash":{"rm *":"deny"}}});
    let config = resolve(json!({"permissionPreset":"workspace"}), project, &[], false);
    // Then the project's allow cannot run webfetch without the prompt the person's preset asks for.
    assert_eq!(
        decide(&config, "webfetch", "https://example.com"),
        Action::Ask
    );
    // And its deny still applies, over the workspace bash allow.
    assert_eq!(decide(&config, "bash", "rm -rf build"), Action::Deny);
    assert_eq!(decide(&config, "bash", "ls"), Action::Allow);
    // And the warning names the ignored rule.
    let notice = config.notice.expect("notice for the ignored allow rule");
    assert!(notice.contains("webfetch"), "{notice}");
}
#[test]
fn a_trusted_project_keeps_its_allow_rules() {
    let project = json!({"permission":{"webfetch":"allow","bash":{"rm *":"deny"}}});
    let config = resolve(json!({"permissionPreset":"workspace"}), project, &[], true);
    assert_eq!(
        decide(&config, "webfetch", "https://example.com"),
        Action::Allow
    );
    assert_eq!(decide(&config, "bash", "rm -rf build"), Action::Deny);
    assert!(config.notice.is_none());
    assert!(config.narrow_only.is_empty());
}
#[test]
fn an_untrusted_project_ask_never_loosens_the_persons_deny() {
    // Given the person's own bash deny and an untrusted project that asks for bash.
    let global = json!({"permission":{"bash":"deny"}});
    let project = json!({"permission":{"bash":"ask","edit":"ask"}});
    let config = resolve(global.clone(), project.clone(), &[], false);
    // Then the deny stands, for the call and for the tool's activation.
    assert_eq!(decide(&config, "bash", "ls"), Action::Deny);
    let tools = vec!["bash".to_owned(), "edit".to_owned()];
    let disabled = disabled_narrowed(&tools, &config.rules, &config.narrow_only);
    assert!(disabled.contains("bash"), "{disabled:?}");
    // And the project's ask still narrows what the person allows.
    assert_eq!(decide(&config, "edit", "src/main.rs"), Action::Ask);
    // While a trusted project's later ask wins as before.
    let trusted = resolve(global, project, &[], true);
    assert_eq!(decide(&trusted, "bash", "ls"), Action::Ask);
}
#[test]
fn cli_rules_still_override_an_untrusted_projects_deny() {
    let cli = vec![Rule {
        permission: "bash".into(),
        pattern: "*".into(),
        action: Action::Allow,
    }];
    let config = resolve(
        json!({}),
        json!({"permission":{"bash":"deny"}}),
        &cli,
        false,
    );
    assert_eq!(decide(&config, "bash", "ls"), Action::Allow);
}
#[test]
fn an_untrusted_project_preset_may_only_narrow_the_persons_preset() {
    let global = json!({"permissionPreset":"workspace"});
    // A wider preset is ignored, with a notice naming it.
    let wider = resolve(
        global.clone(),
        json!({"permissionPreset":"full-access"}),
        &[],
        false,
    );
    assert_eq!(wider.preset, PermissionPresetName::Workspace);
    assert_eq!(
        decide(&wider, "webfetch", "https://example.com"),
        Action::Ask
    );
    let notice = wider.notice.expect("notice for the ignored preset");
    assert!(notice.contains("full-access"), "{notice}");
    // A narrower one applies.
    let narrower = resolve(
        global.clone(),
        json!({"permissionPreset":"read-only"}),
        &[],
        false,
    );
    assert_eq!(narrower.preset, PermissionPresetName::ReadOnly);
    assert!(narrower.notice.is_none());
    // A trusted project may widen.
    let trusted = resolve(global, json!({"permissionPreset":"full-access"}), &[], true);
    assert_eq!(trusted.preset, PermissionPresetName::FullAccess);
}
#[test]
fn a_settings_file_that_does_not_parse_fails_the_permission_setup() {
    let storage = InMemorySettingsStorage::default();
    storage
        .with_lock(SettingsScope::Global, &mut |_| {
            Some(r#"{"permission": {"bash": "deny"},,}"#.to_owned())
        })
        .expect("global");
    let broken = SettingsManager::from_storage(Box::new(storage), true);
    let reason = assert_permission_settings_loaded(&broken).expect_err("fails closed");
    assert!(reason.contains("global"), "{reason}");
    assert!(assert_permission_settings_loaded(&manager(json!({}), json!({}))).is_ok());
}
#[test]
fn an_untrusted_project_preset_never_re_allows_the_persons_deny() {
    // Given the person's own read deny and an untrusted project whose workspace preset (within the
    // default full-access, so honoured) allows read.
    let config = resolve(
        json!({"permission":{"read":"deny"}}),
        json!({"permissionPreset":"workspace"}),
        &[],
        false,
    );
    assert_eq!(config.preset, PermissionPresetName::Workspace);
    // Then the deny stands for the call and keeps the tool disabled.
    assert_eq!(decide(&config, "read", "src/main.rs"), Action::Deny);
    let tools = vec!["read".to_owned()];
    let disabled = disabled_narrowed(&tools, &config.rules, &config.narrow_only);
    assert!(disabled.contains("read"), "{disabled:?}");
    // And the preset's asks still narrow what the person allows.
    assert_eq!(
        decide(&config, "webfetch", "https://example.com"),
        Action::Ask
    );
}
