use crate::common::{Workspace, parse};

const SUBCOMMANDS: [&str; 10] = [
    "help",
    "create-goals",
    "status",
    "complete-goals",
    "checkpoint",
    "steer",
    "add-goal",
    "criteria",
    "record-evidence",
    "record-review-blockers",
];

#[test]
fn help_prints_the_usage_on_stdout_and_exits_zero_without_any_scope() {
    // Given a directory with no ulw-loop state and no scope.
    let ws = Workspace::new();
    // When ulw-loop runs bare, with help, --help or -h.
    for args in [vec![], vec!["help"], vec!["--help"], vec!["-h"]] {
        let outcome = ws.raw(&[], &args);
        // Then the usage is printed on stdout and nothing is created.
        assert_eq!(outcome.code, 0, "{args:?}");
        assert!(outcome.stderr.is_empty(), "{args:?}");
        for word in SUBCOMMANDS {
            assert!(outcome.stdout.contains(word), "{args:?} omits {word}");
        }
    }
    assert!(!ws.path().join(".omo").exists());
}

#[test]
fn the_usage_explains_the_session_scope_and_the_attempt_directory() {
    // Given the usage text.
    let ws = Workspace::new();
    let usage = ws.raw(&[], &["help"]).stdout;
    // When it is read.
    // Then the scope rule, every env name and currentAttemptDir are mentioned.
    assert!(usage.contains("Usage: mhc ulw-loop"));
    assert!(usage.contains("--session-id"));
    for name in [
        "OMO_ULW_LOOP_SESSION_ID",
        "CODEX_SESSION_ID",
        "CODEX_THREAD_ID",
        "PI_SESSION_ID",
    ] {
        assert!(usage.contains(name), "usage omits {name}");
    }
    assert!(usage.contains(".omo/ulw-loop/<id>/"));
    assert!(usage.contains("currentAttemptDir"));
}

#[test]
fn an_unknown_subcommand_is_a_json_error_or_the_usage_on_stderr() {
    // Given a word that is not a subcommand.
    let ws = Workspace::new();
    // When it runs with and without --json.
    let json = ws.raw(&[], &["bogus", "--json"]);
    let text = ws.raw(&[], &["bogus"]);
    // Then the JSON form reports the code on stdout and the text form prints the usage on stderr.
    assert_eq!(json.code, 1);
    assert_eq!(
        parse(&json.stdout)["error"]["code"],
        "ULW_LOOP_SUBCOMMAND_UNKNOWN"
    );
    assert_eq!(text.code, 1);
    assert!(text.stdout.is_empty());
    assert!(
        text.stderr.contains("Usage: mhc ulw-loop"),
        "{}",
        text.stderr
    );
    assert!(!ws.path().join(".omo").exists());
}
