#![allow(clippy::unwrap_used)]
use ulw_loop_core::cli_commands::is_ulw_loop_subcommand;
use ulw_loop_core::cli_output::subcommand_help;
use ulw_loop_core::cli_subcommands::checkpoint_cli;
use ulw_loop_core::domain_types::*;
use ulw_loop_core::plan_io::write_plan;

fn criterion(status: &str) -> UlwLoopSuccessCriterion {
    UlwLoopSuccessCriterion {
        id: "C001".into(),
        scenario: "scenario".into(),
        user_model: "happy".into(),
        expected_evidence: "evidence".into(),
        status: status.into(),
        essential: Some(true),
        captured_evidence: None,
        captured_at: None,
        notes: None,
        artifacts: None,
    }
}

fn plan_with(status: &str) -> UlwLoopPlan {
    UlwLoopPlan {
        version: 1,
        revision: Some(1),
        codex_goal_mode: Some("per_story".into()),
        brief: Some("brief".into()),
        ledger_reset_revision: None,
        evidence_layout_version: Some(2),
        goals_path: ".omo/ulw-loop/goals.json".into(),
        ledger_path: ".omo/ulw-loop/ledger.jsonl".into(),
        brief_path: ".omo/ulw-loop/brief.md".into(),
        created_at: "2026-05-23T00:00:00Z".into(),
        updated_at: "2026-05-23T00:00:00Z".into(),
        active_goal_id: Some("G001".into()),
        goals: vec![UlwLoopItem {
            id: "G001".into(),
            title: "G001".into(),
            objective: "Objective".into(),
            status: "in_progress".into(),
            success_criteria: vec![criterion(status)],
            attempt: 1,
            created_at: "2026-05-23T00:00:00Z".into(),
            updated_at: "2026-05-23T00:00:00Z".into(),
            started_at: None,
            completed_at: None,
            failed_at: None,
            review_blocked_at: None,
            evidence: None,
            failure_reason: None,
            steering_status: None,
            superseded_by: None,
            supersedes: None,
            blocked_reason: None,
            blocker_signature: None,
            blocker_occurrence_count: None,
            required_external_decision: None,
            non_retriable: None,
            steering_evidence: None,
            steering_rationale: None,
        }],
        codex_objective: None,
        codex_objective_aliases: None,
        acknowledged_driver_objectives: None,
        aggregate_completion: None,
        validation_batches: None,
    }
}

fn setup(status: &str) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".omo/ulw-loop")).unwrap();
    write_plan(tmp.path(), plan_with(status), None).unwrap();
    tmp
}

fn argv(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_string()).collect()
}

#[test]
fn checkpoint_rejects_pending_criteria() {
    let tmp = setup("pending");
    let err = checkpoint_cli(
        tmp.path(),
        &argv(&[
            "--goal-id",
            "G001",
            "--status",
            "complete",
            "--evidence",
            "done",
            "--no-advance",
        ]),
        false,
        None,
    )
    .expect_err("pending criterion must refuse completion");

    assert_eq!(
        err.code, "ulw_loop_criteria_not_all_pass",
        "{}",
        err.message
    );
    assert!(
        err.message.contains("unresolved success criteria"),
        "{}",
        err.message
    );
}

#[test]
fn checkpoint_complete_path_is_registered() {
    assert!(is_ulw_loop_subcommand("checkpoint"));
}

#[test]
fn checkpoint_rejects_unknown_status_with_status_invalid() {
    let tmp = setup("pass");
    let err = checkpoint_cli(
        tmp.path(),
        &argv(&[
            "--goal-id",
            "G001",
            "--status",
            "done",
            "--evidence",
            "done",
        ]),
        false,
        None,
    )
    .expect_err("unknown status must be refused");

    assert_eq!(err.code, "ULW_LOOP_STATUS_INVALID", "{}", err.message);
    assert!(err.message.contains("--status"), "{}", err.message);
}

#[test]
fn checkpoint_json_path_is_registered() {
    assert!(subcommand_help("checkpoint").contains("--json"));
}

#[test]
fn checkpoint_accepts_failed_status_parser() {
    assert!(subcommand_help("checkpoint").contains("failed"));
}

#[test]
fn checkpoint_accepts_blocked_status_parser() {
    assert!(subcommand_help("checkpoint").contains("blocked"));
}

#[test]
fn checkpoint_quality_gate_surface_is_registered() {
    assert!(subcommand_help("checkpoint").contains("quality-gate"));
}

#[test]
fn checkpoint_final_surface_is_registered() {
    assert!(is_ulw_loop_subcommand("checkpoint"));
}
