use maho_core::settings_manager::SettingsManager;
use maho_ext_permission_system::{
    cli::{
        DropReason, DroppedEntry, combine_permission_flag, parse_permission_flag,
        parse_permission_flag_entries, parse_permission_preset_name, report_problems,
    },
    events::PermissionEventEmitter,
    path_identity::ExecutedPaths,
    service::{DecisionOptions, PermissionService},
    settings::resolve_permission_config,
    types::{Action, PermissionPresetName, Rule},
};
use std::cell::RefCell;

fn rule(permission: &str, pattern: &str, action: Action) -> Rule {
    Rule {
        permission: permission.into(),
        pattern: pattern.into(),
        action,
    }
}

#[test]
fn complete_flag_values_match_source_matrix() {
    // Given the ten pinned CLI flag cases, including ordered complete rules.
    let cases = [
        ("bash=allow", vec![rule("bash", "*", Action::Allow)]),
        (
            "bash=allow,edit=deny",
            vec![
                rule("bash", "*", Action::Allow),
                rule("edit", "*", Action::Deny),
            ],
        ),
        (
            "bash:git *=allow",
            vec![rule("bash", "git *", Action::Allow)],
        ),
        ("*=allow", vec![rule("*", "*", Action::Allow)]),
        (
            "bash=allow,edit:src/*=deny,write=ask",
            vec![
                rule("bash", "*", Action::Allow),
                rule("edit", "src/*", Action::Deny),
                rule("write", "*", Action::Ask),
            ],
        ),
        (
            "bash = allow , edit = deny",
            vec![
                rule("bash", "*", Action::Allow),
                rule("edit", "*", Action::Deny),
            ],
        ),
        ("", vec![]),
        (
            "bash=allow,invalid,edit=deny",
            vec![
                rule("bash", "*", Action::Allow),
                rule("edit", "*", Action::Deny),
            ],
        ),
        (
            "bash=allow,edit=deny,write=ask",
            vec![
                rule("bash", "*", Action::Allow),
                rule("edit", "*", Action::Deny),
                rule("write", "*", Action::Ask),
            ],
        ),
        (
            "bash:rm -rf *=deny",
            vec![rule("bash", "rm -rf *", Action::Deny)],
        ),
    ];
    for (input, expected) in cases {
        // When the flag is parsed.
        let actual = parse_permission_flag(input);
        // Then every field and the rule order match, not just the count.
        assert_eq!(actual, expected, "{input}");
    }
}

#[test]
fn accepts_all_upstream_preset_names() {
    for (name, preset) in [
        ("full-access", PermissionPresetName::FullAccess),
        ("workspace", PermissionPresetName::Workspace),
        ("accept-edits", PermissionPresetName::AcceptEdits),
        ("auto", PermissionPresetName::Auto),
        ("read-only", PermissionPresetName::ReadOnly),
        ("ask", PermissionPresetName::Ask),
    ] {
        assert_eq!(parse_permission_preset_name(name), Some(preset));
    }
}

fn dropped(entry: &str, reason: DropReason) -> DroppedEntry {
    DroppedEntry {
        entry: entry.into(),
        reason,
    }
}

#[test]
fn malformed_entries_are_dropped_with_their_reason_and_valid_ones_kept() {
    // Given valid entries around one entry of each malformed shape and a blank one.
    let value = "bash=allow,read,=deny,write=,edit=denied,grep:=allow, ,ls:src/*=ask";
    // When the flag is parsed.
    let flag = parse_permission_flag_entries(value);
    // Then the valid entries keep their rules, in order, as `parse_permission_flag` returns them.
    let rules = vec![
        rule("bash", "*", Action::Allow),
        rule("ls", "src/*", Action::Ask),
    ];
    assert_eq!(flag.rules, rules);
    assert_eq!(parse_permission_flag(value), rules);
    // And every malformed entry is dropped with why; the blank one is no entry.
    let expected = vec![
        dropped("read", DropReason::MissingEquals),
        dropped("=deny", DropReason::EmptyPermission),
        dropped("write=", DropReason::EmptyAction),
        dropped("edit=denied", DropReason::UnknownAction),
        dropped("grep:=allow", DropReason::EmptyPattern),
    ];
    assert_eq!(flag.dropped, expected);
}

#[test]
fn a_dropped_entry_report_names_that_entry_and_its_reason_only() {
    // Given a valid entry whose text must not reach the other entry's report.
    let flag = parse_permission_flag_entries("bash:git push *=allow,edit=denied");
    assert_eq!(flag.dropped.len(), 1, "{:?}", flag.dropped);
    // When the dropped entry is reported.
    let report = flag.dropped[0].to_string();
    // Then the report names the entry and the reason, and nothing of the valid entry.
    let reason = DropReason::UnknownAction.describe();
    assert!(report.contains("edit=denied"), "{report}");
    assert!(report.contains(reason), "{report}");
    assert!(!report.contains("git push"), "{report}");
}

/// What `report_problems` sends to the UI and to the diagnostic log.
fn routed(has_ui: bool, problems: &[String]) -> (Vec<String>, Vec<String>) {
    let notified = RefCell::new(Vec::new());
    let logged = RefCell::new(Vec::new());
    report_problems(
        has_ui,
        &|line| notified.borrow_mut().push(line.to_owned()),
        &|line| logged.borrow_mut().push(line.to_owned()),
        problems,
    );
    (notified.into_inner(), logged.into_inner())
}

#[test]
fn problems_are_notified_with_a_ui_and_logged_without_one() {
    let problems = vec!["first".to_owned(), "second".to_owned()];
    assert_eq!(routed(true, &problems), (problems.clone(), Vec::new()));
    assert_eq!(routed(false, &problems), (Vec::new(), problems));
}

#[test]
fn a_report_escapes_control_characters_and_stays_one_line() {
    let (_, logged) = routed(false, &["edit=den\u{1b}[2Jied\nx".to_owned()]);
    assert_eq!(logged, ["edit=den\\u{1b}[2Jied\\nx"]);
}

/// What a session with `flags`, given one after the other, decides for `target`, which `tool` opens
/// below `cwd`, in a session that also has `--permission-preset full-access`.
fn decide_flags(cwd: &std::path::Path, flags: &[&str], tool: &str, target: &str) -> Action {
    let value = flags
        .iter()
        .map(|flag| (*flag).to_owned())
        .reduce(|earlier, later| {
            combine_permission_flag("permission", &earlier, &later).expect("combined")
        })
        .expect("a flag");
    let home = cwd.to_string_lossy();
    let settings =
        SettingsManager::create(&home, &cwd.join("agent").to_string_lossy(), &home, true);
    let preset = Some(PermissionPresetName::FullAccess);
    let rules = resolve_permission_config(
        &settings,
        &parse_permission_flag(&value),
        &home,
        preset,
        true,
    )
    .expect("settings")
    .rules;
    let options = DecisionOptions {
        executed: (tool != "bash").then(|| ExecutedPaths {
            cwd: cwd.into(),
            opened: vec![(target.into(), cwd.join(target))],
        }),
        ..Default::default()
    };
    PermissionService::new(rules, Vec::new(), PermissionEventEmitter::default())
        .decide(tool, target, &options)
        .action
}

#[test]
fn a_later_flag_never_lifts_the_deny_of_a_file() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("secret"), "x").unwrap();
    std::fs::write(dir.path().join("other"), "x").unwrap();
    let absolute = |name: &str| dir.path().join(name).display().to_string();
    let absolute_secret = format!("read:{}=allow", absolute("secret"));
    let below = format!("read:{}=allow", absolute("*"));
    for later in [
        "read:./secret=allow",
        "read:sub/../secret=allow",
        "read:SECRET=allow",
        "read:./s*=ask",
        "read:./*=allow",
        "*:./secret=allow",
        &absolute_secret,
        &below,
    ] {
        for target in ["secret", "./secret", &absolute("secret")] {
            assert_eq!(
                decide_flags(dir.path(), &["read:secret=deny", later], "read", target),
                Action::Deny,
                "{later}: {target}"
            );
        }
    }
    // The other rules of the later flag count.
    let flags = ["read=ask", "read:secret=deny", "read:./other=allow"];
    assert_eq!(
        decide_flags(dir.path(), &flags, "read", "other"),
        Action::Allow
    );
    assert_eq!(
        decide_flags(dir.path(), &flags, "read", "secret"),
        Action::Deny
    );
}

#[test]
fn a_later_flag_is_an_exception_only_when_that_is_certain() {
    let dir = tempfile::tempdir().unwrap();
    for (flags, tool, target, action) in [
        (
            ["bash=deny", "bash:git status=allow"],
            "bash",
            "git status",
            Action::Allow,
        ),
        (
            ["bash=deny", "bash:git status=allow"],
            "bash",
            "rm x",
            Action::Deny,
        ),
        (
            ["bash=deny", "bash:??*=allow"],
            "bash",
            "rm x",
            Action::Deny,
        ),
        (
            ["bash:rm ?=deny", "bash:r* x=allow"],
            "bash",
            "rm x",
            Action::Deny,
        ),
        (
            ["bash:rm *=deny", "bash:r* x=allow"],
            "bash",
            "rm x",
            Action::Deny,
        ),
        (["*=deny", "read=allow"], "read", "file", Action::Allow),
        (["*=deny", "??*=allow"], "bash", "rm x", Action::Deny),
        (
            ["read=deny", "read:docs/*=allow"],
            "read",
            "docs/a",
            Action::Allow,
        ),
        (
            ["read=deny", "read:??*=allow"],
            "read",
            "file",
            Action::Deny,
        ),
        (["read=deny", "read:/*=allow"], "read", "file", Action::Deny),
    ] {
        assert_eq!(
            decide_flags(dir.path(), &flags, tool, target),
            action,
            "{flags:?}: {target}"
        );
    }
}

#[test]
fn a_tool_wide_allow_after_the_deny_of_a_file_is_refused() {
    for later in ["read=allow", "*=allow", "read=ask"] {
        let error = combine_permission_flag("permission", "read:secret=deny", later).unwrap_err();
        assert!(error.contains("read:secret=deny"), "{error}");
    }
    // Repeating the deny would undo the exception of the same value.
    let own = "read:secret/*=deny,read:secret/ok=allow";
    let error = combine_permission_flag("permission", own, "read:./docs/*=allow").unwrap_err();
    assert!(error.contains("read:secret/ok"), "{error}");
}
