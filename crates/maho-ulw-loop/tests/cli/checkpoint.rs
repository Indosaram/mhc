use crate::common::Workspace;
use serde_json::json;

fn two_story_plan() -> Workspace {
    let ws = Workspace::new();
    ws.ok(&["create-goals", "--brief", "- first\n- second"]);
    ws.ok(&["complete-goals"]);
    ws
}

fn checkpoint_complete<'a>(goal: &'a str, evidence: &'a str) -> Vec<&'a str> {
    vec![
        "checkpoint",
        "--goal-id",
        goal,
        "--status",
        "complete",
        "--evidence",
        evidence,
    ]
}

#[test]
fn a_story_that_is_not_last_completes_on_its_essential_criteria_and_advances() {
    // Given an aggregate plan whose first story passes C001 and C002 while C003 stays pending.
    let ws = two_story_plan();
    ws.pass("G001-first", "C001");
    ws.pass("G001-first", "C002");
    // When it is checkpointed complete without a gate.
    let done = ws.ok(&checkpoint_complete("G001-first", "essentials pass"));
    // Then it completes and the next story starts.
    assert_eq!(done["goal"]["status"], "complete");
    assert_eq!(done["ledgerEntry"]["kind"], "goal_completed");
    assert_eq!(done["next"]["resumed"], false);
    assert_eq!(done["next"]["goal"]["id"], "G002-second");
    assert_eq!(done["plan"]["activeGoalId"], "G002-second");
    assert!(done.get("aggregateCompletion").is_none());
}

#[test]
fn no_advance_leaves_the_next_story_unstarted() {
    // Given the same plan.
    let ws = two_story_plan();
    ws.pass("G001-first", "C001");
    ws.pass("G001-first", "C002");
    // When the checkpoint passes --no-advance.
    let mut args = checkpoint_complete("G001-first", "essentials pass");
    args.push("--no-advance");
    let done = ws.ok(&args);
    // Then nothing is started and no story is active.
    assert!(done.get("next").is_none());
    assert!(done["plan"].get("activeGoalId").is_none());
    assert_eq!(done["plan"]["goals"][1]["status"], "pending");
}

#[test]
fn a_non_final_story_with_a_pending_essential_criterion_cannot_complete() {
    // Given a first story where only C001 passes.
    let ws = two_story_plan();
    ws.pass("G001-first", "C001");
    // When it is checkpointed complete.
    let error = ws.err(&checkpoint_complete("G001-first", "not yet"));
    // Then the essential criterion is named.
    assert_eq!(error["code"], "ulw_loop_criteria_not_all_pass");
    assert_eq!(
        error["details"]["unresolved"],
        json!([{"goalId": "G001-first", "id": "C002", "status": "pending"}])
    );
}

#[test]
fn the_final_story_needs_every_criterion_of_its_own_to_pass() {
    // Given the first story is complete and the final story is active with pending criteria.
    let ws = two_story_plan();
    ws.pass("G001-first", "C001");
    ws.pass("G001-first", "C002");
    ws.ok(&checkpoint_complete("G001-first", "essentials pass"));
    // When the final story is checkpointed complete.
    let error = ws.err(&checkpoint_complete("G002-second", "done"));
    // Then all three of its criteria are reported.
    assert_eq!(error["code"], "ulw_loop_criteria_not_all_pass");
    assert_eq!(
        error["details"]["unresolved"]
            .as_array()
            .expect("list")
            .len(),
        3
    );
}

#[test]
fn the_final_story_also_needs_the_criteria_of_the_earlier_stories() {
    // Given the final story passes everything but an earlier story's C003 is still pending.
    let ws = two_story_plan();
    ws.pass("G001-first", "C001");
    ws.pass("G001-first", "C002");
    ws.ok(&checkpoint_complete("G001-first", "essentials pass"));
    ws.pass_all("G002-second");
    // When the final story is checkpointed complete.
    let error = ws.err(&checkpoint_complete("G002-second", "done"));
    // Then the earlier story's pending criterion blocks it.
    assert_eq!(
        error["details"]["unresolved"],
        json!([{"goalId": "G001-first", "id": "C003", "status": "pending"}])
    );
}

#[test]
fn a_checkpoint_names_unknown_stories_and_blank_evidence_with_lowercase_codes() {
    // Given a started plan.
    let ws = two_story_plan();
    // When the story is unknown, the status is wrong, or the evidence is blank.
    let unknown = ws.err(&checkpoint_complete("G404", "x"));
    let status = ws.err(&[
        "checkpoint",
        "--goal-id",
        "G001-first",
        "--status",
        "finished",
        "--evidence",
        "x",
    ]);
    let blank = ws.err(&checkpoint_complete("G001-first", "  "));
    let absent = ws.err(&[
        "checkpoint",
        "--goal-id",
        "G001-first",
        "--status",
        "failed",
    ]);
    // Then each error carries its own stable code.
    assert_eq!(unknown["code"], "ulw_loop_goal_not_found");
    assert_eq!(status["code"], "ULW_LOOP_STATUS_INVALID");
    assert_eq!(blank["code"], "ulw_loop_evidence_required");
    assert_eq!(absent["code"], "ULW_LOOP_ARGUMENT_MISSING");
}

#[test]
fn three_authorization_blockers_in_a_row_ask_for_a_user_decision() {
    // Given three stories.
    let ws = Workspace::new();
    ws.ok(&["create-goals", "--brief", "- one\n- two\n- three"]);
    let fail = |goal: &str| {
        ws.ok(&[
            "checkpoint",
            "--goal-id",
            goal,
            "--status",
            "failed",
            "--evidence",
            "registry token missing (401)",
        ])
    };
    // When each is checkpointed failed with the same authorization problem.
    let first = fail("G001-one");
    let second = fail("G002-two");
    let third = fail("G003-three");
    // Then the first two stay failed and the third needs a user decision and is not retriable.
    assert_eq!(first["goal"]["status"], "failed");
    assert_eq!(second["goal"]["blockerOccurrenceCount"], 2);
    assert_eq!(third["goal"]["status"], "needs_user_decision");
    assert_eq!(third["goal"]["nonRetriable"], true);
    assert_eq!(
        third["goal"]["blockerSignature"],
        "EXTERNAL_AUTHORIZATION_REQUIRED"
    );
    assert_eq!(third["ledgerEntry"]["kind"], "goal_needs_user_decision");
    // And a retry picks a retriable story, never the one waiting for the user.
    let retried = ws.ok(&["complete-goals", "--retry-failed"]);
    assert_eq!(retried["goal"]["id"], "G001-one");
}

#[test]
fn a_run_that_only_waits_for_a_user_decision_hands_off_instead_of_retrying() {
    // Given three authorization failures, with the first two stories then completed.
    let ws = Workspace::new();
    ws.ok(&["create-goals", "--brief", "- one\n- two\n- three"]);
    for goal in ["G001-one", "G002-two", "G003-three"] {
        ws.ok(&[
            "checkpoint",
            "--goal-id",
            goal,
            "--status",
            "failed",
            "--evidence",
            "credentials missing (403)",
        ]);
    }
    for goal in ["G001-one", "G002-two"] {
        ws.pass(goal, "C001");
        ws.pass(goal, "C002");
        ws.ok(&checkpoint_complete(goal, "fixed"));
    }
    // When complete-goals runs with --retry-failed.
    let done = ws.ok(&["complete-goals", "--retry-failed"]);
    // Then it reports a blocked run with a handoff that names the story and says not to retry.
    assert_eq!(done["done"], true);
    assert_eq!(done["blocked"], true);
    let handoff = done["handoff"].as_str().expect("handoff");
    assert!(handoff.contains("G003-three"), "{handoff}");
    assert!(
        handoff.contains("EXTERNAL_AUTHORIZATION_REQUIRED"),
        "{handoff}"
    );
}

#[test]
fn a_blocked_checkpoint_records_the_reason_and_clears_the_active_story() {
    // Given an active story.
    let ws = two_story_plan();
    // When it is checkpointed blocked.
    let blocked = ws.ok(&[
        "checkpoint",
        "--goal-id",
        "G001-first",
        "--status",
        "blocked",
        "--evidence",
        "waiting on the design review",
    ]);
    // Then it is blocked with the evidence as the reason and no story is active.
    assert_eq!(blocked["goal"]["status"], "blocked");
    assert_eq!(
        blocked["goal"]["blockedReason"],
        "waiting on the design review"
    );
    assert_eq!(blocked["ledgerEntry"]["kind"], "goal_blocked");
    assert!(blocked["plan"].get("activeGoalId").is_none());
}

#[test]
fn validation_batches_are_checked_when_the_plan_is_created() {
    // Given brief stories G001-one, G002-two and G003-three.
    let ws = Workspace::new();
    let create = |batches: &str| {
        ws.err(&[
            "create-goals",
            "--brief",
            "- one\n- two\n- three",
            "--validation-batch-json",
            batches,
        ])["code"]
            .as_str()
            .expect("code")
            .to_owned()
    };
    // When the batch definitions are wrong in different ways.
    // Then each mistake has its own code.
    assert_eq!(
        create(r#"[{"batchId":"b","memberIds":["G001-one","G002-two"],"finalGoalId":"G9"}]"#),
        "ULW_LOOP_VALIDATION_BATCH_FINAL_NOT_MEMBER"
    );
    assert_eq!(
        create(r#"[{"batchId":"b","memberIds":["G001-one","G404"],"finalGoalId":"G001-one"}]"#),
        "ULW_LOOP_VALIDATION_BATCH_MEMBER_UNKNOWN"
    );
    assert_eq!(
        create(
            r#"[{"batchId":"a","memberIds":["G001-one","G002-two"],"finalGoalId":"G002-two"},
                {"batchId":"b","memberIds":["G002-two","G003-three"],"finalGoalId":"G003-three"}]"#
        ),
        "ULW_LOOP_VALIDATION_BATCH_OVERLAP"
    );
    assert_eq!(
        create(r#"[{"batchId":"b","memberIds":["G001-one"],"finalGoalId":"G001-one"}]"#),
        "ULW_LOOP_VALIDATION_BATCH_INVALID"
    );
    assert_eq!(
        create(r#"{"batchId":"b"}"#),
        "ULW_LOOP_VALIDATION_BATCH_INVALID"
    );
    assert!(!ws.path().join(".omo/ulw-loop").exists());
}

#[test]
fn the_story_that_closes_a_batch_needs_its_members_and_a_gate() {
    // Given a batch of G001-one and G002-two closed by G002-two, plus a third story.
    let ws = Workspace::new();
    ws.ok(&[
        "create-goals",
        "--brief",
        "- one\n- two\n- three",
        "--validation-batch-json",
        r#"[{"batchId":"b","memberIds":["G001-one","G002-two"],"finalGoalId":"G002-two"}]"#,
    ]);
    ws.ok(&["complete-goals"]);
    // When the closing story is checkpointed while its member is unresolved.
    let open = ws.err(&checkpoint_complete("G002-two", "done"));
    // Then the open member is named.
    assert_eq!(open["code"], "ULW_LOOP_VALIDATION_BATCH_OPEN");
    assert_eq!(open["details"]["batchId"], "b");
    assert_eq!(open["details"]["open"], json!(["G001-one"]));
    // When the member is completed and the closing story is checkpointed without a gate.
    ws.pass("G001-one", "C001");
    ws.pass("G001-one", "C002");
    ws.ok(&checkpoint_complete("G001-one", "member done"));
    let gateless = ws.err(&checkpoint_complete("G002-two", "done"));
    // Then a gate is required.
    assert_eq!(gateless["code"], "ULW_LOOP_VALIDATION_BATCH_GATE_REQUIRED");
}

#[test]
fn a_closing_story_must_report_the_members_criteria_totals_in_its_gate() {
    // Given a two-story batch whose members all pass every criterion.
    let ws = Workspace::new();
    ws.ok(&[
        "create-goals",
        "--brief",
        "- one\n- two\n- three",
        "--validation-batch-json",
        r#"[{"batchId":"b","memberIds":["G001-one","G002-two"],"finalGoalId":"G002-two"}]"#,
    ]);
    ws.ok(&["complete-goals"]);
    ws.pass_all("G001-one");
    ws.ok(&checkpoint_complete("G001-one", "member done"));
    ws.pass_all("G002-two");
    let dir = ws.attempt_dir();
    // When the gate reports the wrong number of criteria.
    let wrong = ws.valid_gate(&dir, 3).to_string();
    let mut args = checkpoint_complete("G002-two", "batch done");
    args.extend(["--quality-gate-json", wrong.as_str()]);
    let mismatch = ws.err(&args);
    // Then the mismatch is reported with the expected counts.
    assert_eq!(mismatch["code"], "ULW_LOOP_VALIDATION_BATCH_GATE_MISMATCH");
    assert_eq!(mismatch["details"]["expected"]["totalCriteria"], 6);
    // When the gate reports the members' totals.
    let right = ws.valid_gate(&dir, 6).to_string();
    let mut args = checkpoint_complete("G002-two", "batch done");
    args.extend(["--quality-gate-json", right.as_str()]);
    let closed = ws.ok(&args);
    // Then the batch closes, a batch_closed entry is written, and the third story starts.
    assert_eq!(closed["goal"]["status"], "complete");
    assert!(
        ws.ledger()
            .iter()
            .any(|entry| entry["kind"] == "batch_closed")
    );
    assert_eq!(closed["next"]["goal"]["id"], "G003-three");
}

#[test]
fn review_blockers_supersede_the_final_story_until_its_blocker_story_completes() {
    // Given a single story whose criteria pass.
    let ws = Workspace::new();
    ws.ok(&["create-goals", "--brief", "- ship it"]);
    ws.ok(&["complete-goals"]);
    ws.pass_all("G001-ship-it");
    // When the review finds blockers.
    let snapshot = r#"{"goal":{"objective":"something else","status":"active"}}"#;
    let blocked = ws.ok(&[
        "record-review-blockers",
        "--goal-id",
        "G001-ship-it",
        "--title",
        "Fix review findings",
        "--objective",
        "Address what the reviewer found",
        "--evidence",
        "the reviewer found a gap",
        "--codex-goal-json",
        snapshot,
    ]);
    // Then the story is review_blocked and linked to a new pending blocker story.
    assert_eq!(blocked["blockedGoal"]["status"], "review_blocked");
    assert_eq!(blocked["blockedGoal"]["supersededBy"], json!(["G002"]));
    assert_eq!(blocked["goal"]["id"], "G002");
    assert_eq!(blocked["goal"]["status"], "pending");
    assert_eq!(blocked["goal"]["supersedes"], json!(["G001-ship-it"]));
    let kinds: Vec<&str> = blocked["ledgerEntries"]
        .as_array()
        .expect("entries")
        .iter()
        .map(|entry| entry["kind"].as_str().expect("kind"))
        .collect();
    assert_eq!(
        kinds,
        ["goal_review_blocked", "goal_added", "blocker_recorded"]
    );
    assert_eq!(blocked["warnings"].as_array().expect("warnings").len(), 1);
    // When the blocker story is started, passes and is checkpointed with a valid gate.
    let started = ws.ok(&["complete-goals"]);
    assert_eq!(started["goal"]["id"], "G002");
    ws.pass_all("G002");
    let gate = ws.valid_gate(&ws.attempt_dir(), 6).to_string();
    let mut args = checkpoint_complete("G002", "blockers fixed");
    args.extend(["--quality-gate-json", gate.as_str()]);
    let finished = ws.ok(&args);
    // Then the aggregate completes.
    assert_eq!(finished["aggregateCompletion"]["status"], "complete");
    assert_eq!(finished["ledgerEntry"]["kind"], "aggregate_completed");
}

#[test]
fn review_blockers_are_only_accepted_for_the_final_story_in_progress() {
    // Given a two-story plan with the first story in progress.
    let ws = two_story_plan();
    let snapshot = r#"{"goal":{"objective":"x","status":"active"}}"#;
    let record = |goal: &str| {
        ws.err(&[
            "record-review-blockers",
            "--goal-id",
            goal,
            "--title",
            "t",
            "--objective",
            "o",
            "--evidence",
            "e",
            "--codex-goal-json",
            snapshot,
        ])["code"]
            .as_str()
            .expect("code")
            .to_owned()
    };
    // When blockers are recorded for a story that is not the last, a pending one, an unknown one.
    // Then each refusal has its own lowercase code.
    assert_eq!(record("G001-first"), "ulw_loop_not_final_story");
    assert_eq!(record("G002-second"), "ulw_loop_goal_not_in_progress");
    assert_eq!(record("G404"), "ulw_loop_goal_not_found");
}
