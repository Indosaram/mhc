use crate::common::{SID, Workspace, parse};
use serde_json::{Value, json};

fn plan_ready_for_the_gate() -> (Workspace, String) {
    let ws = Workspace::new();
    ws.ok(&["create-goals", "--brief", "- ship it"]);
    ws.ok(&["complete-goals"]);
    ws.pass_all("G001-ship-it");
    let dir = ws.attempt_dir();
    (ws, dir)
}

fn final_checkpoint(gate: &str) -> Vec<&str> {
    vec![
        "checkpoint",
        "--goal-id",
        "G001-ship-it",
        "--status",
        "complete",
        "--evidence",
        "everything verified",
        "--quality-gate-json",
        gate,
    ]
}

fn defect_fields(error: &Value) -> Vec<String> {
    error["details"]["fields"]
        .as_array()
        .expect("fields")
        .iter()
        .map(|entry| entry["field"].as_str().expect("field").to_owned())
        .collect()
}

#[test]
fn every_gate_defect_is_reported_in_one_error() {
    // Given a final story whose gate lacks iteration and has a rejecting review.
    let (ws, dir) = plan_ready_for_the_gate();
    let mut gate = ws.valid_gate(&dir, 3);
    gate.as_object_mut()
        .expect("gate object")
        .remove("iteration");
    gate["gateReview"]["recommendation"] = json!("REJECT");
    let gate = gate.to_string();
    // When the final checkpoint runs.
    let error = ws.err(&final_checkpoint(&gate));
    // Then one error lists both defects and the story stays in progress.
    assert_eq!(error["code"], "ULW_LOOP_QUALITY_GATE_INVALID");
    let fields = defect_fields(&error);
    assert!(fields.contains(&"iteration".to_owned()), "{fields:?}");
    assert!(
        fields.contains(&"gateReview.recommendation".to_owned()),
        "{fields:?}"
    );
    assert_eq!(
        ws.ok(&["status"])["plan"]["goals"][0]["status"],
        "in_progress"
    );
}

#[test]
fn a_missing_gate_reports_every_section_as_missing() {
    // Given a final story with passing criteria and no gate.
    let (ws, _dir) = plan_ready_for_the_gate();
    // When the final checkpoint runs without --quality-gate-json.
    let error = ws.err(&[
        "checkpoint",
        "--goal-id",
        "G001-ship-it",
        "--status",
        "complete",
        "--evidence",
        "everything verified",
    ]);
    // Then the four required sections are reported.
    assert_eq!(error["code"], "ULW_LOOP_QUALITY_GATE_INVALID");
    let fields = defect_fields(&error);
    for section in ["manualQa", "gateReview", "iteration", "criteriaCoverage"] {
        assert!(
            fields.contains(&section.to_owned()),
            "{section} in {fields:?}"
        );
    }
}

#[test]
fn an_artifact_outside_the_attempt_directory_is_a_defect_naming_the_path() {
    // Given a gate whose first artifact lives outside the attempt directory.
    let (ws, dir) = plan_ready_for_the_gate();
    ws.write("elsewhere/transcript.txt", "a transcript\n");
    let mut gate = ws.valid_gate(&dir, 3);
    gate["manualQa"]["artifactRefs"][0]["path"] = json!("elsewhere/transcript.txt");
    let gate = gate.to_string();
    // When the final checkpoint runs.
    let error = ws.err(&final_checkpoint(&gate));
    // Then the defect names the path and the attempt directory.
    let defect = error["details"]["fields"]
        .as_array()
        .expect("fields")
        .iter()
        .find(|entry| entry["field"] == "manualQa.artifactRefs[0].path")
        .expect("a defect for the artifact path");
    let message = defect["message"].as_str().expect("message");
    assert!(message.contains("elsewhere/transcript.txt"), "{message}");
    assert!(message.contains(&dir), "{message}");
}

#[test]
fn a_gate_that_points_at_a_missing_or_empty_file_is_a_defect() {
    // Given a valid gate whose review report was emptied.
    let (ws, dir) = plan_ready_for_the_gate();
    let gate = ws.valid_gate(&dir, 3).to_string();
    ws.write(&format!("{dir}/gate-review.md"), "");
    // When the final checkpoint runs.
    let error = ws.err(&final_checkpoint(&gate));
    // Then the report path is reported.
    assert!(defect_fields(&error).contains(&"gateReview.reportPath".to_owned()));
}

#[test]
fn a_valid_gate_completes_the_plan_and_a_different_driver_objective_warns_once() {
    // Given a final story with a valid gate and a driver goal with another objective.
    let (ws, dir) = plan_ready_for_the_gate();
    let gate = ws.valid_gate(&dir, 3).to_string();
    let snapshot = r#"{"goal":{"objective":"other","status":"complete"}}"#;
    let mut args = final_checkpoint(&gate);
    args.extend(["--codex-goal-json", snapshot]);
    // When the final checkpoint runs.
    let done = ws.ok(&args);
    // Then it succeeds with one objective warning that is remembered, and the plan is complete.
    let warnings = done["warnings"].as_array().expect("warnings");
    assert_eq!(warnings.len(), 1);
    assert!(
        warnings[0]
            .as_str()
            .expect("warning")
            .starts_with("driver_objective_differs:")
    );
    assert_eq!(
        done["plan"]["acknowledgedDriverObjectives"],
        json!(["other"])
    );
    assert_eq!(done["plan"]["aggregateCompletion"]["status"], "complete");
    assert_eq!(
        done["aggregateCompletion"]["codexGoal"]["goal"]["objective"],
        "other"
    );
    assert_eq!(done["ledgerEntry"]["kind"], "aggregate_completed");
    assert_eq!(done["ledgerEntry"]["qualityGate"]["surface"], "lazycodex");
    // When the same snapshot is checkpointed again.
    let again = ws.ok(&args);
    // Then no second warning is raised.
    assert_eq!(again["warnings"], json!([]));
}

#[test]
fn a_driver_goal_that_is_still_complete_early_is_advised_to_be_recreated() {
    // Given a two-story plan whose first story passes its essentials.
    let ws = Workspace::new();
    ws.ok(&["create-goals", "--brief", "- first\n- second"]);
    ws.ok(&["complete-goals"]);
    ws.pass("G001-first", "C001");
    ws.pass("G001-first", "C002");
    // When it is checkpointed with a driver goal that is already complete.
    let snapshot = r#"{"goal":{"status":"completed"}}"#;
    let done = ws.ok(&[
        "checkpoint",
        "--goal-id",
        "G001-first",
        "--status",
        "complete",
        "--evidence",
        "essentials pass",
        "--codex-goal-json",
        snapshot,
    ]);
    // Then the next actions say to create the driver goal again.
    let actions = done["nextActions"].as_array().expect("actions");
    assert!(actions.iter().any(|action| {
        action
            .as_str()
            .is_some_and(|text| text.contains("create_goal"))
    }));
}

#[test]
fn an_unusable_driver_snapshot_has_its_own_code() {
    // Given a two-story plan whose first story passes its essentials.
    let ws = Workspace::new();
    ws.ok(&["create-goals", "--brief", "- first\n- second"]);
    ws.ok(&["complete-goals"]);
    ws.pass("G001-first", "C001");
    ws.pass("G001-first", "C002");
    // When a snapshot is neither JSON nor a file.
    let complete = ws.err(&[
        "checkpoint",
        "--goal-id",
        "G001-first",
        "--status",
        "complete",
        "--evidence",
        "essentials pass",
        "--codex-goal-json",
        "not-json-and-no-file",
    ]);
    let failed = ws.err(&[
        "checkpoint",
        "--goal-id",
        "G001-first",
        "--status",
        "failed",
        "--evidence",
        "broke",
        "--codex-goal-json",
        "not-json-and-no-file",
    ]);
    let review = ws.err(&[
        "record-review-blockers",
        "--goal-id",
        "G001-first",
        "--title",
        "t",
        "--objective",
        "o",
        "--evidence",
        "e",
        "--codex-goal-json",
        "{broken",
    ]);
    // Then every command reports the snapshot error and the plan is untouched.
    assert_eq!(complete["code"], "CODEX_GOAL_SNAPSHOT_ERROR");
    assert_eq!(failed["code"], "CODEX_GOAL_SNAPSHOT_ERROR");
    assert_eq!(review["code"], "CODEX_GOAL_SNAPSHOT_ERROR");
    assert_eq!(
        ws.ok(&["status"])["plan"]["goals"][0]["status"],
        "in_progress"
    );
}

#[test]
fn a_bad_snapshot_is_reported_before_pending_criteria() {
    // Given a story whose criteria are still pending.
    let ws = Workspace::new();
    ws.ok(&["create-goals", "--brief", "- first\n- second"]);
    ws.ok(&["complete-goals"]);
    // When it is checkpointed complete with a snapshot that is neither JSON nor a file.
    let error = ws.err(&[
        "checkpoint",
        "--goal-id",
        "G001-first",
        "--status",
        "complete",
        "--evidence",
        "done, I think",
        "--codex-goal-json",
        "not-json-and-no-file",
    ]);
    // Then the snapshot error comes first, not the criteria gate, and the story is unchanged.
    assert_eq!(error["code"], "CODEX_GOAL_SNAPSHOT_ERROR");
    assert_eq!(
        ws.ok(&["status"])["plan"]["goals"][0]["status"],
        "in_progress"
    );
}

#[test]
fn a_gate_failure_and_a_bad_snapshot_are_reported_together() {
    // Given a final story without a gate.
    let (ws, _dir) = plan_ready_for_the_gate();
    // When the final checkpoint also carries an unusable snapshot.
    let error = ws.err(&[
        "checkpoint",
        "--goal-id",
        "G001-ship-it",
        "--status",
        "complete",
        "--evidence",
        "everything verified",
        "--codex-goal-json",
        "not-json-and-no-file",
    ]);
    // Then one gate error carries both messages.
    assert_eq!(error["code"], "ULW_LOOP_QUALITY_GATE_INVALID");
    assert_eq!(
        error["details"]["snapshotError"]["code"],
        "CODEX_GOAL_SNAPSHOT_ERROR"
    );
    assert!(
        error["message"]
            .as_str()
            .expect("message")
            .contains("CODEX_GOAL_SNAPSHOT_ERROR")
    );
}

#[test]
fn a_gate_json_value_that_is_neither_json_nor_a_file_is_refused() {
    // Given a final story.
    let (ws, _dir) = plan_ready_for_the_gate();
    // When --quality-gate-json is not JSON and not a path.
    let error = ws.err(&final_checkpoint("no-such-gate.json"));
    // Then the lowercase input error is reported.
    assert_eq!(error["code"], "ulw_loop_json_input_invalid");
}

#[test]
fn the_gate_can_be_given_as_a_file() {
    // Given a valid gate saved in a file.
    let (ws, dir) = plan_ready_for_the_gate();
    let gate = ws.valid_gate(&dir, 3);
    ws.write("gate.json", &format!("{{\"qualityGate\": {gate}}}"));
    // When the final checkpoint names the file.
    let done = ws.ok(&final_checkpoint("gate.json"));
    // Then the gate wrapped under qualityGate is accepted.
    assert_eq!(done["plan"]["aggregateCompletion"]["status"], "complete");
}

#[test]
fn the_template_follows_the_surface_and_fails_validation_until_it_is_filled() {
    // Given a started story.
    let (ws, dir) = plan_ready_for_the_gate();
    let template = |extra_env: &[(&str, &str)]| {
        let mut env = vec![("PI_SESSION_ID", SID)];
        env.extend_from_slice(extra_env);
        parse(
            &ws.raw(&env, &["checkpoint", "--print-template", "--json"])
                .stdout,
        )
    };
    // When the template is printed on each surface.
    let lazycodex = template(&[]);
    let senpi = template(&[("OMO_AGENT_TOOLKIT_SURFACE", "omo-senpi")]);
    // Then it points into the attempt directory and names the reviewer the surface accepts.
    assert_eq!(lazycodex["ok"], true);
    assert_eq!(lazycodex["attemptDir"], dir);
    assert_eq!(
        lazycodex["qualityGateTemplate"]["manualQa"]["artifactRefs"][0]["path"],
        format!("{dir}/cli-transcript.txt")
    );
    assert_eq!(
        lazycodex["qualityGateTemplate"]["gateReview"]["by"],
        "main-session"
    );
    assert_eq!(
        senpi["qualityGateTemplate"]["gateReview"]["by"],
        "category:deep-high"
    );
    let objective = ws.ok(&["status"])["plan"]["codexObjective"].clone();
    assert_eq!(
        lazycodex["codexGoalTemplate"]["goal"]["objective"],
        objective
    );
    assert_eq!(lazycodex["codexGoalTemplate"]["goal"]["status"], "complete");
    assert!(
        lazycodex["guidance"]
            .as_str()
            .expect("guidance")
            .contains("codexObjective")
    );
    // And the unfilled template is rejected as a gate.
    let unfilled = lazycodex["qualityGateTemplate"].to_string();
    let error = ws.err(&final_checkpoint(&unfilled));
    assert_eq!(error["code"], "ULW_LOOP_QUALITY_GATE_INVALID");
}

#[test]
fn the_template_in_text_mode_is_the_same_object_without_ok() {
    // Given a started story.
    let (ws, _dir) = plan_ready_for_the_gate();
    // When the template is printed without --json.
    let outcome = ws.raw(
        &[("PI_SESSION_ID", SID)],
        &["checkpoint", "--print-template"],
    );
    // Then stdout is one JSON object that carries no ok key.
    assert_eq!(outcome.code, 0);
    let doc = parse(&outcome.stdout);
    assert!(doc.get("ok").is_none());
    assert!(doc.get("qualityGateTemplate").is_some());
    assert!(doc.get("codexGoalTemplate").is_some());
}

#[test]
fn a_code_review_that_watches_is_recorded_on_the_ledger_evidence() {
    // Given a valid gate with a code review that reports WATCH.
    let (ws, dir) = plan_ready_for_the_gate();
    let mut gate = ws.valid_gate(&dir, 3);
    gate["codeReview"] = json!({
        "by": "main-session",
        "recommendation": "APPROVE",
        "codeQualityStatus": "WATCH",
        "reportPath": format!("{dir}/gate-review.md"),
        "evidence": "naming nits remain",
        "blockers": []
    });
    // When the final checkpoint runs on the default surface.
    let done = ws.ok(&final_checkpoint(&gate.to_string()));
    // Then the ledger evidence carries the watch note.
    let evidence = done["ledgerEntry"]["evidence"].as_str().expect("evidence");
    assert!(
        evidence.ends_with(" | codeQuality=WATCH: naming nits remain"),
        "{evidence}"
    );
}

#[test]
fn the_omo_senpi_surface_rejects_a_code_review_and_a_main_session_reviewer() {
    // Given a gate with a code review and a main-session gate reviewer.
    let (ws, dir) = plan_ready_for_the_gate();
    let mut gate = ws.valid_gate(&dir, 3);
    gate["gateReview"]["by"] = json!("main-session");
    gate["codeReview"] = json!({
        "by": "main-session",
        "recommendation": "APPROVE",
        "codeQualityStatus": "CLEAR",
        "reportPath": format!("{dir}/gate-review.md"),
        "evidence": "fine",
        "blockers": []
    });
    let gate = gate.to_string();
    let mut args = final_checkpoint(&gate);
    args.extend(["--session-id", SID, "--json"]);
    // When the checkpoint runs with the surface set to omo-senpi.
    let outcome = ws.raw(&[("OMO_AGENT_TOOLKIT_SURFACE", "omo-senpi")], &args);
    // Then both are defects.
    assert_eq!(outcome.code, 1);
    let error = parse(&outcome.stdout)["error"].clone();
    let fields = defect_fields(&error);
    assert!(fields.contains(&"codeReview".to_owned()), "{fields:?}");
    assert!(fields.contains(&"gateReview.by".to_owned()), "{fields:?}");
}
