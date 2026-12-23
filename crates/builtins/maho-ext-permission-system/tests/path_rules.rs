//! senpi#4391: a path rule decides by the file a call opens, whatever spelling the call used.
use maho_ext_permission_system::{
    events::PermissionEventEmitter,
    parsers::create_builtin_parser_registry,
    service::{DecisionOptions, PermissionService},
    types::{Action, Rule},
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

fn rule(permission: &str, pattern: &str, action: Action) -> Rule {
    Rule {
        permission: permission.into(),
        pattern: pattern.into(),
        action,
    }
}

/// A project with `secret/key` and `docs/guide`.
fn project() -> (tempfile::TempDir, PathBuf) {
    let root = tempfile::tempdir().expect("root");
    let project = root.path().join("project");
    for (folder, file) in [("secret", "key"), ("docs", "guide")] {
        std::fs::create_dir_all(project.join(folder)).expect("folder");
        std::fs::write(project.join(folder).join(file), "x").expect("file");
    }
    (root, project)
}

/// The strictest decision over every request one call makes.
fn decide(rules: &[Rule], approved: &[Rule], cwd: &Path, tool: &str, input: &Value) -> Action {
    let service = PermissionService::new(
        rules.to_vec(),
        approved.to_vec(),
        PermissionEventEmitter::default(),
    );
    let mut action = Action::Allow;
    for request in create_builtin_parser_registry().parse(tool, input, (cwd, Path::new("/home/u")))
    {
        let options = DecisionOptions {
            rule_aliases: request.rule_aliases.clone(),
            original_paths: request.original_paths.clone(),
            executed: request.executed.clone(),
        };
        for pattern in &request.patterns {
            match service
                .decide(&request.permission, pattern, &options)
                .action
            {
                Action::Deny => return Action::Deny,
                Action::Ask => action = Action::Ask,
                Action::Allow => {}
            }
        }
    }
    action
}

fn with_path(rules: &[Rule], cwd: &Path, tool: &str, path: &str) -> Action {
    let input = if tool == "apply_patch" {
        json!({ "input": format!("*** Begin Patch\n*** Add File: {path}\n+x\n*** End Patch") })
    } else {
        json!({ "path": path, "pattern": "x" })
    };
    decide(rules, &[], cwd, tool, &input)
}

const PATH_TOOLS: [&str; 10] = [
    "read",
    "write",
    "edit",
    "multiedit",
    "apply_patch",
    "grep",
    "ls",
    "find",
    "glob",
    "monitor",
];

fn denied_secret() -> [Rule; 2] {
    [
        rule("*", "*", Action::Allow),
        rule("*", "secret/**", Action::Deny),
    ]
}

#[test]
fn a_denied_folder_is_denied_in_every_spelling() {
    let (_root, project) = project();
    let absolute = project.join("secret").join("key").display().to_string();
    for tool in PATH_TOOLS {
        for path in [
            "secret/key",
            "./secret/key",
            "docs/../secret/key",
            "secret/not-there-yet",
            "./secret/new/not-there-yet",
            absolute.as_str(),
        ] {
            assert_eq!(
                with_path(&denied_secret(), &project, tool, path),
                Action::Deny,
                "{tool} {path}"
            );
        }
        for path in ["docs/guide", "./docs/guide", "secret-not"] {
            assert_eq!(
                with_path(&denied_secret(), &project, tool, path),
                Action::Allow,
                "{tool} {path}"
            );
        }
    }
}

#[test]
fn an_absolute_rule_covers_a_relative_path() {
    let (_root, project) = project();
    let rules = [
        rule("*", "*", Action::Allow),
        // The separators of a rule built from the home directory are mixed on Windows.
        rule(
            "*",
            &format!("{}/secret/*", project.display()),
            Action::Deny,
        ),
    ];
    for tool in PATH_TOOLS {
        assert_eq!(
            with_path(&rules, &project, tool, "secret/key"),
            Action::Deny,
            "{tool}"
        );
    }
}

#[test]
fn another_case_is_the_same_folder_only_where_the_volume_says_so() {
    let (_root, project) = project();
    let expected = if project.join("SECRET").exists() {
        Action::Deny
    } else {
        Action::Allow
    };
    for path in ["SECRET/key", "Secret/not-there-yet"] {
        assert_eq!(
            with_path(&denied_secret(), &project, "write", path),
            expected,
            "{path}"
        );
    }
}

#[cfg(windows)]
#[test]
fn a_denied_file_is_denied_behind_a_windows_name_ending() {
    let (_root, project) = project();
    let rules = [
        rule("*", "*", Action::Allow),
        rule("read", "secret/key", Action::Deny),
    ];
    for path in [
        r"secret\key",
        "secret/key.",
        "secret/key ",
        "secret/key::$DATA",
        "secret./key",
    ] {
        assert_eq!(
            with_path(&rules, &project, "read", path),
            Action::Deny,
            "{path:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_denied_folder_stays_denied_through_a_link() {
    use std::os::unix::fs::symlink;
    let (_root, project) = project();
    symlink("secret", project.join("link")).expect("link");
    symlink("secret/new", project.join("dangling")).expect("dangling link");
    for tool in PATH_TOOLS {
        for path in ["link/key", "link/not-there-yet", "dangling"] {
            assert_eq!(
                with_path(&denied_secret(), &project, tool, path),
                Action::Deny,
                "{tool} {path}"
            );
        }
        // A rule written through the link means the same folder.
        let rules = [
            rule("*", "*", Action::Allow),
            rule("*", "link/*", Action::Deny),
        ];
        assert_eq!(
            with_path(&rules, &project, tool, "secret/key"),
            Action::Deny,
            "{tool}"
        );
    }
}

/// The system applies `..` to the folder a link leads to; the write tool folds it in the text before it opens the file.
#[cfg(unix)]
#[test]
fn a_parent_step_after_a_link_is_read_the_way_the_tool_opens_it() {
    let (_root, project) = project();
    std::fs::create_dir(project.join("secret/sub")).expect("folder");
    std::os::unix::fs::symlink("secret/sub", project.join("link")).expect("link");
    // multiedit has no tool of ours, so both readings count.
    for (tool, expected) in [
        ("monitor", Action::Deny),
        ("multiedit", Action::Deny),
        ("write", Action::Allow),
    ] {
        assert_eq!(
            with_path(&denied_secret(), &project, tool, "link/../key"),
            expected,
            "{tool}"
        );
    }
}

/// Links named like the home spellings must not lead the tool to another file than the one the rules judged.
#[cfg(unix)]
#[tokio::test]
async fn monitor_opens_the_file_the_rules_decide_on() {
    use maho_ext_terminal::{
        manager::TerminalManager, monitor_registry::MonitorRegistry,
        terminal_manifest_model::FileEvent, tools::monitor::execute_monitor,
    };
    let (_root, project) = project();
    std::fs::create_dir(project.join("secret/sub")).expect("folder");
    for (target, link) in [("secret", "~"), ("secret", "$HOME"), ("secret/sub", "link")] {
        std::os::unix::fs::symlink(target, project.join(link)).expect("link");
    }
    let mut manager = TerminalManager::default();
    let mut registry = MonitorRegistry::new(|_| {});
    for path in [
        "docs/guide",
        "@docs/guide",
        "~/key",
        "$HOME/key",
        "link/../key",
    ] {
        let input = json!({ "description": "watch", "path": path, "event": "modify" });
        let location = (project.as_path(), Path::new("/home/u"));
        let judged = create_builtin_parser_registry()
            .parse("monitor", &input, location)
            .into_iter()
            .find_map(|request| request.executed)
            .expect("the file the rules decide on");
        let started = execute_monitor(&mut manager, &mut registry, &input, &project, None);
        let details = started.details.expect("a started watch");
        let watched = details["bash_id"].as_str().expect("id");
        let (expected, _) = registry
            .register_file("judged", &judged.opened[0].1, FileEvent::Modify, 60_000)
            .expect("judged watch");
        let (watched, expected) = (
            registry.file_checkpoint(watched).expect("checkpoint"),
            registry.file_checkpoint(&expected).expect("checkpoint"),
        );
        assert_eq!(watched, expected, "{path}");
    }
    registry.dispose();
    let decided = |path| with_path(&denied_secret(), &project, "monitor", path);
    assert_eq!(decided("$HOME/key"), Action::Deny);
    assert_eq!(decided("~/key"), Action::Allow);
}

#[cfg(unix)]
#[test]
fn a_path_that_cannot_be_resolved_is_refused_only_beside_a_deny_rule() {
    use std::os::unix::fs::symlink;
    let (_root, project) = project();
    symlink("b", project.join("a")).expect("link");
    symlink("a", project.join("b")).expect("link");
    assert_eq!(
        with_path(&denied_secret(), &project, "write", "a/key"),
        Action::Deny
    );
    let without_deny = [
        rule("*", "*", Action::Allow),
        rule("edit", "docs/*", Action::Ask),
    ];
    assert_eq!(
        with_path(&without_deny, &project, "write", "a/key"),
        Action::Allow
    );
}

#[test]
fn an_allowed_folder_grants_nothing_outside_it() {
    let (_root, project) = project();
    let rules = [
        rule("*", "*", Action::Ask),
        rule("edit", "secret/**", Action::Deny),
        rule("edit", "docs/**", Action::Allow),
        rule("grep", "docs/**", Action::Allow),
    ];
    for (path, expected) in [
        ("docs/guide", Action::Allow),
        ("./docs/guide", Action::Allow),
        ("secret/../docs/guide", Action::Allow),
        ("docs/../secret/key", Action::Deny),
        ("docs/../notes", Action::Ask),
    ] {
        assert_eq!(
            with_path(&rules, &project, "write", path),
            expected,
            "{path}"
        );
    }
    // Every path of one call is decided by itself.
    let grep = |paths: Value| {
        decide(
            &rules,
            &[],
            &project,
            "grep",
            &json!({ "pattern": "x", "path": paths }),
        )
    };
    assert_eq!(grep(json!(["./docs/guide"])), Action::Allow);
    assert_eq!(grep(json!(["./docs/guide", "secret"])), Action::Ask);
}

#[test]
fn a_leading_wildcard_allow_does_not_match_the_name_of_the_project() {
    let (_root, project) = project();
    let rules = [
        rule("*", "*", Action::Ask),
        rule("edit", "*project*", Action::Allow),
        rule("edit", "*.md", Action::Allow),
    ];
    assert_eq!(
        with_path(&rules, &project, "write", "docs/guide"),
        Action::Ask
    );
    assert_eq!(
        with_path(&rules, &project, "write", "./docs/new.md"),
        Action::Allow
    );
}

#[test]
fn a_remembered_path_is_allowed_in_another_spelling() {
    let (_root, project) = project();
    let rules = [rule("*", "*", Action::Ask)];
    let approved = [rule("edit", "docs/guide", Action::Allow)];
    let write = |path: &str| {
        decide(
            &rules,
            &approved,
            &project,
            "write",
            &json!({ "path": path }),
        )
    };
    assert_eq!(write("./docs/guide"), Action::Allow);
    assert_eq!(write("docs/other"), Action::Ask);
}

/// "Always allow" for one external file stores its folder, so the next file there does not ask.
#[test]
fn an_approved_external_folder_covers_its_other_files() {
    let (root, project) = project();
    let outside = root.path().join("outside");
    std::fs::create_dir(&outside).expect("outside");
    let rules = [
        rule("*", "*", Action::Allow),
        rule("external_directory", "*", Action::Ask),
    ];
    let input = |path: &Path| json!({ "path": path });
    let approved: Vec<Rule> = create_builtin_parser_registry()
        .parse(
            "write",
            &input(&outside.join("one.txt")),
            (&project, Path::new("/home/u")),
        )
        .into_iter()
        .filter(|request| request.permission == "external_directory")
        .flat_map(|request| request.always)
        .map(|pattern| rule("external_directory", &pattern, Action::Allow))
        .collect();
    let write = |path: &Path| decide(&rules, &approved, &project, "write", &input(path));
    assert_eq!(write(&outside.join("two.txt")), Action::Allow);
    assert_eq!(write(&root.path().join("two.txt")), Action::Ask);
}
