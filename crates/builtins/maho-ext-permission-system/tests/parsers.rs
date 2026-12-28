use maho_ext_permission_system::{
    events::PermissionEventEmitter,
    external_dir::resolve_without_open,
    parsers::{ShellKind, create_builtin_parser_registry, create_builtin_parser_registry_in},
    service::{DecisionOptions, PermissionService},
    types::{Action, Rule},
};
use maho_tools::path_utils::resolve_to_cwd;
use serde_json::json;
use std::path::Path;
fn parse(
    name: &str,
    input: serde_json::Value,
) -> Vec<maho_ext_permission_system::parsers::PermissionRequest> {
    create_builtin_parser_registry().parse(
        name,
        &input,
        (Path::new("/workspace/project"), Path::new("/home/user")),
    )
}
#[test]
fn bash_prefix() {
    let r = parse("bash", json!({"command":"git status"}));
    assert_eq!(r[0].permission, "bash");
    assert_eq!(r[0].patterns, vec!["git status"]);
}
#[test]
fn bash_timeout() {
    assert_eq!(
        parse("bash", json!({"command":"sleep 5","timeout":10}))[0].permission,
        "bash"
    );
}
#[test]
fn stdin_class() {
    assert_eq!(
        parse("bash_input", json!({"input":"rm -rf /etc"}))[0].permission,
        "bash"
    );
}
#[test]
fn agy_command_tools_are_judged_as_bash() {
    for (name, input) in [
        ("run_command", json!({"CommandLine":"rm -rf /etc"})),
        (
            "manage_task",
            json!({"Action":"send_input","TaskId":"t","Input":"rm -rf /etc"}),
        ),
    ] {
        let requests = parse(name, input);
        assert_eq!(requests[0].permission, "bash", "{name}");
        assert_eq!(requests[0].patterns, ["rm -rf /etc"], "{name}");
    }
    assert!(parse("manage_task", json!({"Action":"list"})).is_empty());
    assert_eq!(
        parse("run_workflow", json!({"Script":"x"}))[0].permission,
        "run_workflow"
    );
}
#[test]
fn file_tools() {
    for name in ["edit", "write", "multiedit", "read"] {
        let r = parse(name, json!({"path":"src/index.ts"}));
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].patterns, vec!["src/index.ts"]);
        assert_eq!(
            r[0].permission,
            if name == "read" { "read" } else { "edit" }
        );
    }
}
#[test]
fn aliases() {
    assert_eq!(
        parse("read", json!({"file_path":"src/foo"}))[0].patterns,
        vec!["src/foo"]
    );
}
#[test]
fn read_permission_alias_scopes_external_always_to_parent() {
    let requests = parse("read_permission", json!({"path":"/mhc-outside/config"}));
    assert_eq!(requests[0].permission, "read");
    assert_eq!(requests[1].permission, "external_directory");
    assert_eq!(requests[1].always, vec!["/mhc-outside/*"]);
}
#[test]
fn external_file() {
    let r = parse("write", json!({"path":"/mhc-outside/config"}));
    assert_eq!(r[1].permission, "external_directory");
    assert_eq!(r[1].always, vec!["/mhc-outside/*"]);
}
#[test]
fn grep_pattern() {
    assert_eq!(
        parse("grep", json!({"pattern":"TODO"}))[0].patterns,
        vec!["TODO"]
    );
}
#[test]
fn grep_path() {
    let r = parse("grep", json!({"path":"/mhc-outside","pattern":"TODO"}));
    assert_eq!(r[0].patterns, vec!["/mhc-outside"]);
    assert_eq!(r[1].always, vec!["/mhc-outside/*"]);
}
#[test]
fn grep_empty_path_does_not_fall_back_to_pattern() {
    // Given an explicitly empty path and a nonempty pattern.
    let input = json!({"path":"","pattern":"TODO"});
    // When the grep permission is parsed.
    let requests = parse("grep", input);
    // Then the string path is the one search path (senpi v2026.10.27-2 array-aware grep), not the pattern.
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].permission, "grep");
    assert_eq!(requests[0].patterns, vec![""]);
}
#[test]
fn grep_path_array_gates_every_element() {
    // Given a grep over a workspace path and an external one (senpi#4311).
    let requests = parse(
        "grep",
        json!({"pattern":"TOKEN","path":["src","/mhc-outside"]}),
    );
    // Then each element is a grep pattern and only the external one is classified.
    assert_eq!(requests[0].patterns, vec!["src", "/mhc-outside"]);
    assert_eq!(requests[1].permission, "external_directory");
    assert_eq!(requests[1].patterns, vec!["/mhc-outside"]);
    assert_eq!(requests[1].always, vec!["/mhc-outside/*"]);
}
#[test]
fn custom_parser_empty_yields_zero_requests() {
    let mut registry = create_builtin_parser_registry();
    registry.set_definition_resolver(std::sync::Arc::new(|name| {
        if name == "omo_browser_bridge" {
            let mut def = maho_ext_api::ToolDefinition::new(
                "omo_browser_bridge",
                "desc",
                json!({}),
                std::sync::Arc::new(|_| Box::pin(async { panic!() })),
            );
            def.permission_parser = Some(std::sync::Arc::new(|_input, _cwd| Vec::new()));
            Some(def)
        } else {
            None
        }
    }));
    let requests = registry.parse(
        "omo_browser_bridge",
        &json!({}),
        (Path::new("/workspace"), Path::new("/home/user")),
    );
    assert!(requests.is_empty());
}
#[test]
fn custom_parser_returns_custom_requests() {
    let mut registry = create_builtin_parser_registry();
    registry.set_definition_resolver(std::sync::Arc::new(|name| {
        if name == "custom_tool" {
            let mut def = maho_ext_api::ToolDefinition::new(
                "custom_tool",
                "desc",
                json!({}),
                std::sync::Arc::new(|_| Box::pin(async { panic!() })),
            );
            def.permission_parser = Some(std::sync::Arc::new(|input, _cwd| {
                let target = input
                    .get("target")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("default");
                vec![maho_ext_api::ToolPermissionRequest::new(
                    "custom_perm",
                    vec![target.to_string()],
                    vec![format!("{target}/*")],
                )]
            }));
            Some(def)
        } else {
            None
        }
    }));
    let requests = registry.parse(
        "custom_tool",
        &json!({"target": "resource"}),
        (Path::new("/workspace"), Path::new("/home/user")),
    );
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].permission, "custom_perm");
    assert_eq!(requests[0].patterns, vec!["resource"]);
    assert_eq!(requests[0].always, vec!["resource/*"]);
}
#[test]
fn list_default() {
    for name in ["find", "ls"] {
        let r = parse(name, json!({}));
        assert_eq!(r[0].permission, "list");
        assert_eq!(r[0].patterns, vec!["."]);
    }
}
#[test]
fn glob_uses_list_permission() {
    let r = parse("glob", json!({"path":"src"}));
    assert_eq!(r[0].permission, "list");
    assert_eq!(r[0].patterns, vec!["src"]);
}
#[test]
fn fallback() {
    assert_eq!(parse("unknown", json!({}))[0].patterns, vec!["*"]);
}
#[test]
fn apply_patch_explicit_file_uses_edit_permission() {
    let requests = parse("apply_patch", json!({"path":"src/file.rs"}));
    assert_eq!(requests[0].permission, "edit");
    assert_eq!(requests[0].patterns, vec!["src/file.rs"]);
}

/// The read tool unquotes a path that does not exist as written, so the parser must classify the
/// unquoted file: a quoted outside path still asks external_directory, and a quoted credential
/// file still asks credential_file.
#[test]
fn quoted_read_path_is_classified_as_the_file_the_read_tool_opens() {
    let project = tempfile::tempdir().expect("project");
    let outside = tempfile::tempdir().expect("outside");
    let secret = outside.path().join("secret.txt");
    std::fs::write(&secret, "x").expect("secret");
    let secret = std::fs::canonicalize(&secret).expect("canonical secret");
    let home = Path::new("/home/user");
    for quoted in [
        format!("'{}'", secret.display()),
        format!("\"{}\"", secret.display()),
        format!("@'{}'", secret.display()),
    ] {
        let requests = create_builtin_parser_registry().parse(
            "read",
            &json!({ "path": quoted }),
            (project.path(), home),
        );
        let external = requests
            .iter()
            .find(|request| request.permission == "external_directory")
            .unwrap_or_else(|| panic!("{quoted}: external_directory request in {requests:?}"));
        assert_eq!(
            external.patterns,
            vec![secret.to_string_lossy().into_owned()]
        );
        assert_eq!(external.original_paths, Some(vec![quoted.clone()]));
        assert_eq!(
            maho_ext_permission_system::parsers::resolve_read_path(&quoted, project.path()),
            secret.to_string_lossy()
        );
    }

    let agent = tempfile::tempdir().expect("agent");
    std::fs::write(agent.path().join("auth.json"), "{}").expect("auth");
    let registry = create_builtin_parser_registry_in(agent.path(), ShellKind::Bash);
    let quoted = format!("'{}'", agent.path().join("auth.json").display());
    let requests = registry.parse("read", &json!({ "path": quoted }), (project.path(), home));
    assert!(
        requests
            .iter()
            .any(|request| request.permission == "credential_file"),
        "{requests:?}"
    );
}

#[test]
fn a_quoted_path_that_exists_as_written_is_not_unquoted() {
    let project = tempfile::tempdir().expect("project");
    let literal = project.path().join("'name'");
    std::fs::write(&literal, "x").expect("literal");
    assert_eq!(
        maho_ext_permission_system::parsers::resolve_read_path("'name'", project.path()),
        literal.to_string_lossy()
    );
    // Neither the quoted nor the unquoted spelling exists: the unquoted path is returned.
    assert_eq!(
        maho_ext_permission_system::parsers::resolve_read_path("'missing'", project.path()),
        project.path().join("missing").to_string_lossy()
    );
}

/// One table through the tools' resolver and the permission parser: what is checked is what is opened.
#[test]
fn a_path_spelling_is_checked_where_the_tool_opens_it() {
    let root = tempfile::tempdir().expect("root");
    let project = root.path().join("project");
    std::fs::create_dir(&project).expect("project");
    let kept = root.path().join("own\u{3000}space");
    std::fs::create_dir(&kept).expect("kept");
    let unix_tmp = if cfg!(windows) {
        std::env::temp_dir()
    } else {
        "/tmp".into()
    };
    let home = maho_core::config::home_dir_path();
    let registry = create_builtin_parser_registry();
    for (raw, opened) in [
        ("~/mhc-spelling-x".to_owned(), home.join("mhc-spelling-x")),
        (
            "/tmp/mhc-spelling-x".to_owned(),
            unix_tmp.join("mhc-spelling-x"),
        ),
        (
            "file:///tmp/mhc-spelling-x".to_owned(),
            unix_tmp.join("mhc-spelling-x"),
        ),
        (kept.display().to_string(), kept.clone()),
        (format!("@{}", kept.display()), kept.clone()),
        ("../own\u{3000}space".to_owned(), kept.clone()),
        (
            "../new\u{3000}name".to_owned(),
            root.path().join("new name"),
        ),
    ] {
        assert_eq!(resolve_to_cwd(&raw, &project), opened, "{raw}");
        for tool in ["write", "edit", "ls", "find", "grep", "read"] {
            let requests = registry.parse(tool, &json!({ "path": raw }), (&project, &home));
            let external = requests
                .iter()
                .find(|request| request.permission == "external_directory")
                .unwrap_or_else(|| panic!("{tool} {raw}: {requests:?}"));
            assert_eq!(
                external.patterns,
                [resolve_without_open(&opened).to_string_lossy()],
                "{tool} {raw}"
            );
        }
    }
}

fn external_action(rule: String, path: &str, cwd: &Path) -> Action {
    let requests = create_builtin_parser_registry().parse(
        "write",
        &json!({ "path": path }),
        (cwd, Path::new("/home/user")),
    );
    let external = requests
        .into_iter()
        .find(|request| request.permission == "external_directory")
        .expect("external request");
    let rules = [("*".to_owned(), Action::Allow), (rule, Action::Deny)]
        .map(|(pattern, action)| Rule {
            permission: "external_directory".into(),
            pattern,
            action,
        })
        .to_vec();
    PermissionService::new(rules, Vec::new(), PermissionEventEmitter::default())
        .decide(
            "external_directory",
            &external.patterns[0],
            &DecisionOptions {
                rule_aliases: external.rule_aliases,
                original_paths: external.original_paths,
                ..DecisionOptions::default()
            },
        )
        .action
}

#[test]
fn a_denied_folder_with_its_own_unicode_space_stays_denied() {
    let root = tempfile::tempdir().expect("root");
    let project = root.path().join("project");
    std::fs::create_dir(&project).expect("project");
    let denied = resolve_without_open(&root.path().join("kept\u{3000}out"));
    std::fs::create_dir(&denied).expect("denied");
    std::fs::write(denied.join("f.txt"), "x").expect("file");
    for path in [
        denied.join("f.txt").display().to_string(),
        "../kept\u{3000}out/f.txt".to_owned(),
    ] {
        assert_eq!(
            external_action(denied.join("*").display().to_string(), &path, &project),
            Action::Deny,
            "{path}"
        );
    }
}

/// Git Bash's `/tmp` is `%TEMP%`, so a rule in either spelling governs both.
#[cfg(windows)]
#[test]
fn a_tmp_rule_and_a_temporary_directory_rule_govern_the_same_files() {
    let temp = std::env::temp_dir();
    let native = temp.join("mhc-spelling-x").display().to_string();
    for rule in ["/tmp/*".to_owned(), temp.join("*").display().to_string()] {
        for path in ["/tmp/mhc-spelling-x", native.as_str()] {
            assert_eq!(
                external_action(rule.clone(), path, Path::new(r"C:\mhc-project")),
                Action::Deny,
                "{rule} {path}"
            );
        }
    }
}

#[test]
fn a_credential_file_is_protected_in_every_spelling_the_tool_opens() {
    let root = tempfile::tempdir().expect("root");
    let agent = root.path().join("agent\u{3000}dir");
    std::fs::create_dir(&agent).expect("agent");
    let auth = agent.join("auth.json");
    std::fs::write(&auth, "{}").expect("auth");
    let registry = create_builtin_parser_registry_in(&agent, ShellKind::Bash);
    for path in [auth.display().to_string(), format!("@{}", auth.display())] {
        for tool in ["write", "edit", "grep"] {
            let requests = registry.parse(
                tool,
                &json!({ "path": path }),
                (root.path(), Path::new("/home/user")),
            );
            assert!(
                requests
                    .iter()
                    .any(|request| request.permission == "credential_file"),
                "{tool} {path}: {requests:?}"
            );
        }
    }
}

#[test]
fn a_denied_external_folder_stays_denied_in_the_case_its_volume_ignores() {
    let root = tempfile::tempdir().expect("root");
    let project = root.path().join("project");
    std::fs::create_dir(&project).expect("project");
    let real = resolve_without_open(root.path());
    std::fs::create_dir(real.join("denied")).expect("denied");
    let expected = if real.join("DENIED").exists() {
        Action::Deny
    } else {
        Action::Allow
    };
    assert_eq!(
        external_action(
            format!("{}/denied/*", real.display()),
            "../DENIED/f.txt",
            &project
        ),
        expected
    );
    assert_eq!(
        external_action(
            format!("{}/denied/*", real.display()),
            "../denied/f.txt",
            &project
        ),
        Action::Deny
    );
}

/// The decision a remembered `echo` approval gives a command that runs in `shell`.
fn remembered_echo(command: &str, shell: ShellKind) -> Action {
    let rule = |pattern: &str, action| Rule {
        permission: "bash".into(),
        pattern: pattern.into(),
        action,
    };
    let service = PermissionService::new(
        vec![rule("*", Action::Ask), rule("rmdir *", Action::Deny)],
        vec![rule("echo", Action::Allow), rule("echo *", Action::Allow)],
        PermissionEventEmitter::default(),
    );
    let project = Path::new("/workspace/project");
    let requests = create_builtin_parser_registry_in(Path::new("/agent"), shell).parse(
        "bash",
        &json!({ "command": command }),
        (project, Path::new("/home/user")),
    );
    let mut action = Action::Allow;
    for request in requests
        .iter()
        .filter(|request| request.permission == "bash")
    {
        for pattern in &request.patterns {
            match service
                .decide("bash", pattern, &DecisionOptions::default())
                .action
            {
                Action::Deny => return Action::Deny,
                Action::Ask if !request.auto_approve_ask => action = Action::Ask,
                Action::Ask | Action::Allow => {}
            }
        }
    }
    action
}

#[test]
fn a_command_of_another_shell_is_not_approved_by_a_bash_reading() {
    for shell in [ShellKind::Bash, ShellKind::Sh] {
        assert_eq!(remembered_echo("echo hi", shell), Action::Allow);
        assert_eq!(remembered_echo("echo '& del x &'", shell), Action::Allow);
    }
    for shell in [ShellKind::Cmd, ShellKind::Powershell] {
        assert_eq!(remembered_echo("echo '& del x &'", shell), Action::Ask);
        assert_eq!(remembered_echo("echo hi", shell), Action::Ask);
        assert_eq!(remembered_echo("echo '& rmdir x &'", shell), Action::Deny);
    }
}

/// Git Bash opens `/tmp/x` below `%TEMP%`; cmd.exe opens `\tmp\x`.
#[cfg(windows)]
#[test]
fn a_bash_command_path_is_checked_where_the_shell_opens_it() {
    let external = |shell| {
        create_builtin_parser_registry_in(Path::new(r"C:\agent"), shell)
            .parse(
                "bash",
                &json!({"command": "cat /tmp/mhc-spelling-x"}),
                (Path::new(r"C:\mhc-project"), Path::new(r"C:\Users\u")),
            )
            .into_iter()
            .find(|request| request.permission == "external_directory")
            .expect("external request")
            .patterns
    };
    let native = resolve_without_open(&std::env::temp_dir().join("mhc-spelling-x"));
    assert_eq!(external(ShellKind::Bash), [native.to_string_lossy()]);
    assert_ne!(external(ShellKind::Cmd), [native.to_string_lossy()]);
}
