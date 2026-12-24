use maho_ext_permission_system::{
    cli::parse_permission_preset_name,
    config::{PresetContext, rules_for_preset_in},
    evaluate::evaluate,
    events::PermissionEventEmitter,
    external_dir::{extract_external_paths, is_credential_path},
    non_interactive::handle_no_ui,
    parsers::{ShellKind, create_builtin_parser_registry_in},
    types::*,
};
use std::path::Path;

fn context() -> PresetContext {
    PresetContext {
        agent_dir: "/home/u/.mhc/agent".into(),
        temp_dir: "/tmp".into(),
    }
}
fn guarded() -> Ruleset {
    rules_for_preset_in(PermissionPresetName::Guarded, &context())
}
fn request(permission: &str, pattern: &str) -> Request {
    Request {
        id: "g-1".into(),
        session_id: "s".into(),
        permission: permission.into(),
        patterns: vec![pattern.into()],
        always: vec![],
        original_paths: None,
        metadata: Default::default(),
        wider_always: None,
        tool: None,
    }
}

#[test]
fn guarded_parses_and_round_trips_through_serde_for_handover() {
    assert_eq!(
        parse_permission_preset_name("guarded"),
        Some(PermissionPresetName::Guarded)
    );
    assert_eq!(
        serde_json::to_value(PermissionPresetName::Guarded).expect("json"),
        serde_json::json!("guarded")
    );
    let back: PermissionPresetName =
        serde_json::from_value(serde_json::json!("guarded")).expect("parse");
    assert_eq!(back, PermissionPresetName::Guarded);
}

#[test]
fn guarded_allows_mhc_owned_paths_and_asks_for_credentials_and_system_temp() {
    let rules = guarded();
    assert_eq!(
        evaluate(
            "external_directory",
            "/home/u/.mhc/agent/sessions/*",
            &[&rules]
        )
        .action,
        Action::Allow
    );
    assert_eq!(
        evaluate("external_directory", "/home/u/.mhc/memory/*", &[&rules]).action,
        Action::Allow
    );
    assert_eq!(
        evaluate("external_directory", "/home/u/.mhc/agent/*", &[&rules]).action,
        Action::Ask
    );
    assert_eq!(
        evaluate("credential_file", "/home/u/.mhc/agent/auth.json", &[&rules]).action,
        Action::Ask
    );
    assert_eq!(
        evaluate("external_directory", "/tmp/*", &[&rules]).action,
        Action::Ask
    );
}

#[test]
fn credential_files_are_detected_even_when_cwd_is_the_agent_dir() {
    let agent = Path::new("/home/u/.mhc/agent");
    let home = Path::new("/home/u");
    assert!(is_credential_path("auth.json", agent, home, agent));
    assert!(is_credential_path("./auth.json.lock", agent, home, agent));
    let parsers = create_builtin_parser_registry_in(agent, ShellKind::Bash);
    for name in [
        "legacy-credentials.json",
        ".legacy-credentials-moving.json",
        "oauth.json",
        "oauth.json.migrated",
    ] {
        assert!(is_credential_path(name, agent, home, agent), "{name}");
        let requests = parsers.parse(
            "bash",
            &serde_json::json!({ "command": format!("cat {name}") }),
            (agent, home),
        );
        assert!(
            requests
                .iter()
                .any(|request| request.permission == "credential_file"),
            "{name}"
        );
    }
    assert!(is_credential_path(
        "/home/u/.mhc/agent/auth.json",
        Path::new("/work"),
        home,
        agent
    ));
    assert!(!is_credential_path("settings.json", agent, home, agent));
    assert!(!is_credential_path(
        "auth.json",
        Path::new("/work"),
        home,
        agent
    ));
    // Headless: the credential request is asked, so it is refused, not silently allowed.
    assert_eq!(
        evaluate(
            "credential_file",
            "/home/u/.mhc/agent/auth.json",
            &[&guarded()]
        )
        .action,
        Action::Ask
    );
    let outcome = handle_no_ui(
        &request("credential_file", "auth.json"),
        false,
        &PermissionEventEmitter::default(),
    )
    .expect("emit");
    assert_eq!(outcome.reply, Reply::Reject);
}

#[test]
fn headless_external_access_is_rejected_with_actionable_message() {
    let outcome = handle_no_ui(
        &request("external_directory", "/etc/passwd"),
        false,
        &PermissionEventEmitter::default(),
    )
    .expect("emit");
    assert_eq!(
        outcome.message.as_deref(),
        Some(
            "Permission required to access /etc/passwd outside the working directory. Allow it with --permission external_directory=allow, set permissionPreset to \"full-access\", or add a permission rule."
        )
    );
}

#[test]
fn headless_cli_override_allows_external_access() {
    // The CLI override is merged into the session rules, so the service never asks and no-UI is not reached.
    let mut rules = guarded();
    rules.push(Rule {
        permission: "external_directory".into(),
        pattern: "*".into(),
        action: Action::Allow,
    });
    assert_eq!(
        evaluate("external_directory", "/etc/passwd", &[&rules]).action,
        Action::Allow
    );
}

#[test]
fn read_of_auth_json_with_cwd_equal_to_agent_dir_is_refused_headlessly_through_the_registry() {
    let agent = tempfile::tempdir().expect("agent dir");
    let home = Path::new("/home/u");
    let registry = create_builtin_parser_registry_in(agent.path(), ShellKind::Bash);
    let requests = registry.parse(
        "read",
        &serde_json::json!({ "path": "auth.json" }),
        (agent.path(), home),
    );
    let credential = requests
        .iter()
        .find(|request| request.permission == "credential_file")
        .expect("credential_file request for auth.json");
    let rules = rules_for_preset_in(
        PermissionPresetName::Guarded,
        &PresetContext {
            agent_dir: agent.path().into(),
            temp_dir: "/tmp".into(),
        },
    );
    assert_eq!(
        evaluate("credential_file", &credential.patterns[0], &[&rules]).action,
        Action::Ask
    );
    let outcome = handle_no_ui(
        &request("credential_file", &credential.patterns[0]),
        false,
        &PermissionEventEmitter::default(),
    )
    .expect("emit");
    assert_eq!(outcome.reply, Reply::Reject);
    // The same file is not a credential under a different session agent dir.
    let other = tempfile::tempdir().expect("other dir");
    let registry = create_builtin_parser_registry_in(other.path(), ShellKind::Bash);
    assert!(
        registry
            .parse(
                "read",
                &serde_json::json!({ "path": "auth.json" }),
                (agent.path(), home)
            )
            .iter()
            .all(|request| request.permission != "credential_file")
    );
}

#[test]
fn shell_detection_limits_are_documented_best_effort() {
    // IS-1 best-effort statement: only literal path-like tokens are inspected. Indirection is NOT detected.
    let cwd = Path::new("/workspace/project");
    let home = Path::new("/home/u");
    assert!(extract_external_paths("FOO=/etc/x cat $FOO", cwd, home).is_empty());
    assert!(extract_external_paths("python -c 'open(\"/etc/x\")'", cwd, home).is_empty());
    assert_eq!(
        extract_external_paths("cat /etc/passwd", cwd, home),
        vec!["/etc/passwd"]
    );
}

#[test]
fn a_credential_file_is_protected_under_its_other_names() {
    let root = tempfile::tempdir().expect("root");
    let agent = root.path().join("agent");
    let project = root.path().join("project");
    std::fs::create_dir(&agent).expect("agent");
    std::fs::create_dir(&project).expect("project");
    std::fs::write(agent.join("auth.json"), "{}").expect("auth");
    std::fs::write(agent.join("settings.json"), "{}").expect("settings");
    std::fs::hard_link(agent.join("auth.json"), project.join("notes.txt")).expect("hard link");
    let home = Path::new("/home/u");
    let protected = |path: &str| is_credential_path(path, &project, home, &agent);
    assert!(protected("notes.txt"));
    assert!(!protected("../agent/settings.json"));
    // Another case is the same file only where the volume says so.
    assert_eq!(
        protected("../agent/AUTH.JSON"),
        agent.join("AUTH.JSON").exists()
    );
    // The bare name in a command is looked at in any case too.
    let requests = create_builtin_parser_registry_in(&agent, ShellKind::Bash).parse(
        "bash",
        &serde_json::json!({ "command": "cat AUTH.JSON" }),
        (&agent, home),
    );
    assert_eq!(
        requests
            .iter()
            .any(|request| request.permission == "credential_file"),
        agent.join("AUTH.JSON").exists()
    );
}

/// The lock file does not exist yet, so only its name can be compared.
#[cfg(any(windows, target_os = "macos"))]
#[test]
fn a_missing_credential_file_is_protected_in_another_case() {
    let agent = tempfile::tempdir().expect("agent");
    let home = Path::new("/home/u");
    assert!(is_credential_path(
        "AUTH.JSON.LOCK",
        agent.path(),
        home,
        agent.path()
    ));
}

#[cfg(windows)]
#[test]
fn a_credential_file_is_protected_behind_a_windows_name_ending() {
    let agent = tempfile::tempdir().expect("agent");
    std::fs::write(agent.path().join("auth.json"), "{}").expect("auth");
    let home = Path::new(r"C:\Users\u");
    for name in ["auth.json.", "auth.json ", "auth.json::$DATA"] {
        assert!(
            is_credential_path(name, agent.path(), home, agent.path()),
            "{name:?}"
        );
    }
}
