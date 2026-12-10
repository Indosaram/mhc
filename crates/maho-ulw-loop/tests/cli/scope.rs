use crate::common::{SID, Workspace, parse};
use maho_ulw_loop::scope::{normalize_session_id, resolve_session_id};
use serde_json::json;

#[test]
fn a_command_without_any_scope_is_refused_and_creates_no_state() {
    // Given no --session-id flag and no scope env.
    let ws = Workspace::new();
    // When status runs.
    let outcome = ws.raw(&[], &["status", "--json"]);
    // Then it exits 1 with the scope error on stdout and no .omo directory exists.
    assert_eq!(outcome.code, 1);
    let doc = parse(&outcome.stdout);
    assert_eq!(doc["ok"], json!(false));
    assert_eq!(doc["error"]["code"], "ULW_LOOP_SESSION_SCOPE_REQUIRED");
    assert!(!ws.path().join(".omo").exists());
}

#[test]
fn the_text_mode_error_is_one_prefixed_line_on_stderr() {
    // Given no scope.
    let ws = Workspace::new();
    // When status runs without --json.
    let outcome = ws.raw(&[], &["status"]);
    // Then stdout stays empty and stderr carries the prefixed message.
    assert_eq!(outcome.code, 1);
    assert!(outcome.stdout.is_empty());
    assert!(
        outcome.stderr.starts_with("[ulw-loop] "),
        "{}",
        outcome.stderr
    );
}

#[test]
fn an_env_session_id_is_normalized_into_a_directory_name() {
    // Given only PI_SESSION_ID=team/a b.
    let ws = Workspace::new();
    // When create-goals runs.
    let outcome = ws.raw(
        &[("PI_SESSION_ID", "team/a b")],
        &["create-goals", "--brief", "speed up startup", "--json"],
    );
    // Then the state lives in .omo/ulw-loop/team-a-b/ and the plan names that directory.
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let doc = parse(&outcome.stdout);
    assert_eq!(
        doc["plan"]["goalsPath"],
        ".omo/ulw-loop/team-a-b/goals.json"
    );
    assert!(
        ws.path()
            .join(".omo/ulw-loop/team-a-b/revisions/00000001.json")
            .is_file()
    );
}

#[test]
fn an_earlier_env_name_wins_over_a_later_one() {
    // Given OMO_ULW_LOOP_SESSION_ID and PI_SESSION_ID are both set.
    let ws = Workspace::new();
    // When create-goals runs.
    let outcome = ws.raw(
        &[
            ("PI_SESSION_ID", "late"),
            ("OMO_ULW_LOOP_SESSION_ID", "early"),
        ],
        &["create-goals", "--brief", "one thing", "--json"],
    );
    // Then the state is kept under the first name in the lookup order.
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(ws.path().join(".omo/ulw-loop/early").is_dir());
    assert!(!ws.path().join(".omo/ulw-loop/late").exists());
}

#[test]
fn the_session_flag_wins_over_the_env() {
    // Given PI_SESSION_ID is set.
    let ws = Workspace::new();
    // When create-goals runs with --session-id.
    let outcome = ws.raw(
        &[("PI_SESSION_ID", "from-env")],
        &[
            "create-goals",
            "--brief=one thing",
            "--session-id=from-flag",
            "--json",
        ],
    );
    // Then the flag's session holds the state.
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(ws.path().join(".omo/ulw-loop/from-flag").is_dir());
    assert!(!ws.path().join(".omo/ulw-loop/from-env").exists());
}

#[test]
fn a_blank_session_flag_is_refused_even_when_the_env_is_set() {
    // Given a scope env.
    let ws = Workspace::new();
    // When status runs with --session-id "".
    let outcome = ws.raw(
        &[("PI_SESSION_ID", SID)],
        &["status", "--session-id", "", "--json"],
    );
    // Then the flag error is reported instead of falling back to the env.
    assert_eq!(outcome.code, 1);
    assert_eq!(
        parse(&outcome.stdout)["error"]["code"],
        "ULW_LOOP_SESSION_ID_REQUIRED"
    );
}

#[test]
fn the_scope_error_lists_the_sessions_that_exist() {
    // Given a session with a plan.
    let ws = Workspace::new();
    ws.ok(&["create-goals", "--brief", "- one"]);
    // When a command runs with no scope.
    let outcome = ws.raw(&[], &["status", "--json"]);
    // Then the error names the existing session.
    let doc = parse(&outcome.stdout);
    assert_eq!(doc["error"]["code"], "ULW_LOOP_SESSION_SCOPE_REQUIRED");
    assert_eq!(doc["error"]["details"]["existingSessionIds"], json!([SID]));
}

#[test]
fn a_missing_plan_names_the_recovery_command_and_the_other_sessions() {
    // Given a session "other" with a plan.
    let ws = Workspace::new();
    ws.raw(
        &[],
        &[
            "create-goals",
            "--brief",
            "- one",
            "--session-id",
            "other",
            "--json",
        ],
    );
    // When status runs in a session that has none.
    let error = ws.err(&["status"]);
    // Then the plan is reported missing with the create-goals command and the other session.
    assert_eq!(error["code"], "ULW_LOOP_PLAN_MISSING");
    assert!(
        error["message"]
            .as_str()
            .expect("message")
            .contains("create-goals")
    );
    assert_eq!(error["details"]["existingSessionIds"], json!(["other"]));
}

#[test]
fn session_ids_are_reduced_to_safe_directory_names() {
    // Given ids with separators, dots and spaces.
    // When they are normalized.
    // Then only a flat safe name remains, and an id with nothing usable is rejected.
    assert_eq!(normalize_session_id("a/b").as_deref(), Some("a-b"));
    assert_eq!(normalize_session_id("../x y").as_deref(), Some("x-y"));
    assert_eq!(normalize_session_id("..\\..\\up").as_deref(), Some("up"));
    assert_eq!(normalize_session_id(".hidden.").as_deref(), Some("hidden"));
    assert_eq!(normalize_session_id("..").as_deref(), None);
    assert_eq!(normalize_session_id("  / ").as_deref(), None);
}

#[test]
fn the_first_usable_env_value_decides() {
    // Given a blank value for the first env name and a usable one for the second.
    let args = maho_ulw_loop::args::Args::new(&[]);
    let env = |name: &str| match name {
        "OMO_ULW_LOOP_SESSION_ID" => Some("..".to_owned()),
        "CODEX_SESSION_ID" => Some("codex-1".to_owned()),
        _ => None,
    };
    // When the scope is resolved.
    let sid = resolve_session_id(&args, &env, std::path::Path::new("."));
    // Then the unusable value is skipped.
    assert_eq!(sid.expect("a scope"), "codex-1");
}
