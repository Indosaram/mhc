use maho_ext_permission_system::{
    cli::{
        DropReason, DroppedEntry, parse_permission_flag, parse_permission_flag_entries,
        parse_permission_preset_name, report_problems,
    },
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
