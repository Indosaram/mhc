use crate::common::{Workspace, parse};
use serde_json::{Value, json};

fn started_plan(brief: &str) -> Workspace {
    let ws = Workspace::new();
    ws.ok(&["create-goals", "--brief", brief]);
    ws.ok(&["complete-goals"]);
    ws
}

fn revision_files(ws: &Workspace) -> usize {
    std::fs::read_dir(ws.path().join(".omo/ulw-loop/qa7/revisions"))
        .expect("revisions directory")
        .count()
}

fn goal_ids(plan: &Value) -> Vec<String> {
    plan["goals"]
        .as_array()
        .expect("goals")
        .iter()
        .map(|goal| goal["id"].as_str().expect("id").to_owned())
        .collect()
}

fn add_subgoal<'a>(title: &'a str, objective: &'a str) -> Vec<&'a str> {
    vec![
        "steer",
        "--kind",
        "add_subgoal",
        "--title",
        title,
        "--objective",
        objective,
        "--evidence",
        "the user asked for it",
        "--rationale",
        "it is part of the request",
    ]
}

#[test]
fn an_added_subgoal_is_audited_and_a_repeat_with_the_same_key_changes_nothing() {
    // Given a started plan.
    let ws = started_plan("- add retry");
    let mut args = add_subgoal("Write docs", "Document the retry flag");
    args.extend(["--idempotency-key", "docs-1"]);
    // When the proposal is steered in.
    let first = ws.ok(&args);
    // Then the story exists and the audit records the invariant and both snapshots.
    assert_eq!(first["accepted"], true);
    assert_eq!(first["deduped"], false);
    assert_eq!(first["plan"]["goals"][1]["id"], "G002");
    assert_eq!(first["plan"]["goals"][1]["title"], "Write docs");
    assert_eq!(first["audit"]["kind"], "add_subgoal");
    assert_eq!(first["audit"]["source"], "cli");
    assert_eq!(first["audit"]["invariant"]["accepted"], true);
    assert_eq!(first["audit"]["before"]["goalCount"], 1);
    assert_eq!(first["audit"]["after"]["goalCount"], 2);
    assert_eq!(first["audit"]["after"]["goals"][0]["id"], "G002");
    let revisions = revision_files(&ws);
    // When the same proposal arrives again with the same idempotency key.
    let again = ws.ok(&args);
    // Then it is reported as deduped and nothing is written.
    assert_eq!(again["accepted"], true);
    assert_eq!(again["deduped"], true);
    assert!(again["audit"].get("before").is_none());
    assert_eq!(revision_files(&ws), revisions);
    let accepted = ws
        .ledger()
        .iter()
        .filter(|entry| entry["kind"] == "steering_accepted")
        .count();
    assert_eq!(accepted, 1);
}

#[test]
fn a_proposal_that_touches_a_protected_field_is_rejected_and_changes_no_story() {
    // Given a started plan.
    let ws = started_plan("- add retry");
    let before = ws.ok(&["status"])["plan"]["goals"].clone();
    let proposals = json!([{
        "kind": "add_subgoal", "evidence": "e", "rationale": "r",
        "title": "Sneaky", "objective": "Do it", "status": "complete"
    }])
    .to_string();
    // When it is steered through --proposals-json.
    let outcome = ws.run(&["steer", "--proposals-json", &proposals]);
    // Then it exits 1, reports the field, and the stories are unchanged.
    assert_eq!(outcome.code, 1);
    let doc = parse(&outcome.stdout);
    assert_eq!(doc["ok"], false);
    assert_eq!(doc["accepted"], false);
    let reason = doc["rejectedReasons"][0].as_str().expect("reason");
    assert!(
        reason.starts_with("index 0:") && reason.contains("status"),
        "{reason}"
    );
    assert_eq!(doc["plan"]["goals"], before);
    assert!(
        ws.ledger()
            .iter()
            .any(|entry| entry["kind"] == "steering_rejected")
    );
}

#[test]
fn one_rejected_proposal_stops_the_whole_batch() {
    // Given a started plan and a batch of a valid and an invalid proposal.
    let ws = started_plan("- add retry");
    let proposals = json!([
        {"kind": "add_subgoal", "evidence": "e1", "rationale": "r1",
         "title": "Fine", "objective": "A fine story"},
        {"kind": "add_subgoal", "evidence": " ", "rationale": "r2",
         "title": "No evidence", "objective": "Missing proof"}
    ])
    .to_string();
    // When the batch is steered.
    let outcome = ws.run(&["steer", "--proposals-json", &proposals]);
    // Then nothing is applied and each result says why.
    assert_eq!(outcome.code, 1);
    let doc = parse(&outcome.stdout);
    assert_eq!(doc["accepted"], false);
    assert_eq!(doc["results"][0]["accepted"], false);
    assert!(
        doc["results"][0]["rejectedReasons"][0]
            .as_str()
            .expect("reason")
            .starts_with("not applied")
    );
    assert!(
        doc["results"][1]["rejectedReasons"][0]
            .as_str()
            .expect("reason")
            .contains("evidence")
    );
    assert_eq!(goal_ids(&doc["plan"]), ["G001-add-retry"]);
}

#[test]
fn batch_items_see_the_plan_as_the_earlier_items_left_it() {
    // Given a started plan and a batch that adds two stories and then reorders them.
    let ws = started_plan("- add retry");
    let proposals = json!([
        {"kind": "add_subgoal", "evidence": "e", "rationale": "r",
         "title": "Alpha", "objective": "First added"},
        {"kind": "add_subgoal", "evidence": "e", "rationale": "r",
         "title": "Beta", "objective": "Second added"},
        {"kind": "reorder_pending", "evidence": "e", "rationale": "r",
         "pendingOrder": ["G003", "G002"]}
    ])
    .to_string();
    // When the batch is steered.
    let done = ws.ok(&["steer", "--proposals-json", &proposals]);
    // Then all three apply in one revision and the listed stories come first.
    assert_eq!(done["accepted"], true);
    assert_eq!(done["results"].as_array().expect("results").len(), 3);
    assert_eq!(goal_ids(&done["plan"]), ["G003", "G002", "G001-add-retry"]);
}

#[test]
fn splitting_a_pending_story_replaces_it_and_keeps_its_validation_batch_whole() {
    // Given a plan with a batch of the first two stories, closed by the second.
    let ws = Workspace::new();
    ws.ok(&[
        "create-goals",
        "--brief",
        "- one\n- two\n- three",
        "--validation-batch-json",
        r#"[{"batchId":"b","memberIds":["G001-one","G002-two"],"finalGoalId":"G002-two"}]"#,
    ]);
    ws.ok(&["complete-goals"]);
    // When the second story is split in two.
    let children =
        r#"[{"title":"Part A","objective":"Do A"},{"title":"Part B","objective":"Do B"}]"#;
    let done = ws.ok(&[
        "steer",
        "--kind",
        "split_subgoal",
        "--goal-id",
        "G002-two",
        "--children",
        children,
        "--evidence",
        "it is too big",
        "--rationale",
        "two smaller stories are easier to verify",
    ]);
    // Then the replacements follow it, it is superseded, and the batch now ends with the last one.
    assert_eq!(
        goal_ids(&done["plan"]),
        ["G001-one", "G002-two", "G004", "G005", "G003-three"]
    );
    assert_eq!(done["plan"]["goals"][1]["steeringStatus"], "superseded");
    assert_eq!(
        done["plan"]["goals"][1]["supersededBy"],
        json!(["G004", "G005"])
    );
    assert_eq!(done["plan"]["goals"][2]["supersedes"], json!(["G002-two"]));
    let batch = &done["plan"]["validationBatches"][0];
    assert_eq!(batch["memberIds"], json!(["G001-one", "G004", "G005"]));
    assert_eq!(batch["finalGoalId"], "G005");
    assert!(
        ws.ledger()
            .iter()
            .any(|entry| entry["kind"] == "batch_updated")
    );
}

#[test]
fn revising_a_criterion_keeps_the_story_active_and_uses_its_own_ledger_kind() {
    // Given a started story.
    let ws = started_plan("- add retry");
    // When a placeholder criterion is replaced.
    let done = ws.ok(&[
        "steer",
        "--kind",
        "revise_criterion",
        "--goal-id",
        "G001-add-retry",
        "--criterion-id",
        "C001",
        "--scenario",
        "curl /x twice",
        "--expected-evidence",
        "http dump",
        "--evidence",
        "the placeholder says nothing",
        "--rationale",
        "a concrete scenario is verifiable",
    ]);
    // Then the criterion changed, the story is still active, and the entry is criteria_revised.
    let criterion = &done["plan"]["goals"][0]["successCriteria"][0];
    assert_eq!(criterion["scenario"], "curl /x twice");
    assert_eq!(criterion["expectedEvidence"], "http dump");
    assert_eq!(done["plan"]["activeGoalId"], "G001-add-retry");
    let entry = ws
        .ledger()
        .into_iter()
        .find(|entry| entry["kind"] == "criteria_revised")
        .expect("criteria_revised entry");
    assert_eq!(entry["criterionId"], "C001");
    assert_eq!(entry["mutationKind"], "revise_criterion");
}

#[test]
fn a_criterion_update_must_name_a_known_user_model_but_legacy_names_are_tolerated() {
    // Given a started story.
    let ws = started_plan("- add retry");
    let revise = |model: &str| {
        ws.run(&[
            "steer",
            "--kind",
            "revise_criterion",
            "--goal-id",
            "G001-add-retry",
            "--criterion-id",
            "C002",
            "--user-model",
            model,
            "--evidence",
            "e",
            "--rationale",
            "r",
        ])
    };
    // When an unknown model, then a legacy model, is proposed.
    let unknown = revise("hostile-robot");
    let legacy = revise("expert_adversarial");
    // Then the unknown one is rejected and the legacy one accepted.
    assert_eq!(unknown.code, 1);
    assert!(
        parse(&unknown.stdout)["rejectedReasons"][0]
            .as_str()
            .expect("reason")
            .contains("userModel")
    );
    assert_eq!(legacy.code, 0, "{}", legacy.stdout);
}

#[test]
fn only_pending_stories_can_be_reordered_or_reworded() {
    // Given a started first story and a pending second one.
    let ws = started_plan("- one\n- two");
    // When the active story is reordered, and when it is reworded.
    let reorder = ws.run(&[
        "steer",
        "--kind",
        "reorder_pending",
        "--order",
        r#"["G001-one"]"#,
        "--evidence",
        "e",
        "--rationale",
        "r",
    ]);
    let reword = ws.run(&[
        "steer",
        "--kind",
        "revise_pending_wording",
        "--goal-id",
        "G001-one",
        "--title",
        "Renamed",
        "--evidence",
        "e",
        "--rationale",
        "r",
    ]);
    // Then both are rejected because the story is not pending.
    for outcome in [reorder, reword] {
        assert_eq!(outcome.code, 1);
        let reason = parse(&outcome.stdout)["rejectedReasons"][0]
            .as_str()
            .expect("reason")
            .to_owned();
        assert!(reason.contains("pending"), "{reason}");
    }
    // When the pending story is reworded.
    let done = ws.ok(&[
        "steer",
        "--kind",
        "revise_pending_wording",
        "--goal-id",
        "G002-two",
        "--title",
        "Second, renamed",
        "--evidence",
        "the first draft was vague",
        "--rationale",
        "clearer wording",
    ]);
    // Then the title changes and the steering evidence is kept on the story.
    assert_eq!(done["plan"]["goals"][1]["title"], "Second, renamed");
    assert_eq!(
        done["plan"]["goals"][1]["steeringEvidence"],
        "the first draft was vague"
    );
    assert_eq!(
        done["plan"]["goals"][1]["steeringRationale"],
        "clearer wording"
    );
}

#[test]
fn marking_a_story_blocked_without_replacements_blocks_it_for_good() {
    // Given a started first story and a pending second one.
    let ws = started_plan("- one\n- two");
    // When the second story is marked blocked.
    let done = ws.ok(&[
        "steer",
        "--kind",
        "mark_blocked_superseded",
        "--goal-id",
        "G002-two",
        "--blocked-reason",
        "needs a vendor answer",
        "--evidence",
        "the vendor has not replied",
        "--rationale",
        "it cannot proceed",
    ]);
    // Then it is blocked on both axes and never counts as resolved.
    let story = &done["plan"]["goals"][1];
    assert_eq!(story["status"], "blocked");
    assert_eq!(story["steeringStatus"], "blocked");
    assert_eq!(story["blockedReason"], "needs a vendor answer");
    assert_eq!(done["audit"]["targetGoalIds"], json!(["G002-two"]));
}

#[test]
fn an_annotation_records_the_reasoning_without_touching_any_story() {
    // Given a started plan.
    let ws = started_plan("- add retry");
    let before = ws.ok(&["status"])["plan"]["goals"].clone();
    // When a ledger annotation is steered.
    let done = ws.ok(&[
        "steer",
        "--kind",
        "annotate_ledger",
        "--evidence",
        "the build takes four minutes",
        "--rationale",
        "worth remembering for the next story",
    ]);
    // Then the stories are unchanged and the ledger has the entry.
    assert_eq!(done["plan"]["goals"], before);
    assert!(
        ws.ledger()
            .iter()
            .any(|entry| entry["kind"] == "steering_accepted")
    );
}

#[test]
fn proposals_that_read_as_weakening_verification_are_rejected() {
    // Given a started plan.
    let ws = started_plan("- add retry");
    let steer = |objective: &str| ws.run(&add_subgoal("Cleanup", objective));
    // When one proposal skips a review and another merely documents the review process.
    let skipping = steer("Skip the final review to save time");
    let documenting = steer("Document the review process for contributors");
    // Then only the first is rejected.
    assert_eq!(skipping.code, 1);
    assert!(
        parse(&skipping.stdout)["rejectedReasons"][0]
            .as_str()
            .expect("reason")
            .contains("verification")
    );
    assert_eq!(documenting.code, 0, "{}", documenting.stdout);
}

#[test]
fn a_finished_run_can_no_longer_be_steered() {
    // Given a plan that has completed.
    let ws = Workspace::new();
    ws.finish_single_story_plan();
    // When a proposal is steered.
    let outcome = ws.run(&add_subgoal("Late idea", "Too late"));
    // Then it is rejected because the run is complete.
    assert_eq!(outcome.code, 1);
    let reason = parse(&outcome.stdout)["rejectedReasons"][0]
        .as_str()
        .expect("reason")
        .to_owned();
    assert!(reason.contains("already complete"), "{reason}");
}

#[test]
fn steer_arguments_are_checked_before_anything_is_written() {
    // Given a started plan.
    let ws = started_plan("- add retry");
    let steer = |extra: &[&str]| {
        let mut args = vec!["steer"];
        args.extend_from_slice(extra);
        ws.err(&args)["code"].as_str().expect("code").to_owned()
    };
    let revisions = revision_files(&ws);
    // When the arguments are incomplete or inconsistent in different ways.
    // Then every mistake maps to its own code.
    assert_eq!(steer(&[]), "ULW_LOOP_STEERING_KIND_REQUIRED");
    assert_eq!(steer(&["--kind", "nope"]), "ULW_LOOP_STEERING_KIND_INVALID");
    assert_eq!(
        steer(&[
            "--kind",
            "annotate_ledger",
            "--source",
            "rumor",
            "--evidence",
            "e",
            "--rationale",
            "r"
        ]),
        "ULW_LOOP_STEERING_SOURCE_INVALID"
    );
    assert_eq!(
        steer(&[
            "--kind",
            "add_subgoal",
            "--evidence",
            "e",
            "--rationale",
            "r"
        ]),
        "ULW_LOOP_STEERING_FIELD_REQUIRED"
    );
    assert_eq!(
        steer(&[
            "--kind",
            "split_subgoal",
            "--evidence",
            "e",
            "--rationale",
            "r"
        ]),
        "ULW_LOOP_GOAL_ID_REQUIRED"
    );
    assert_eq!(
        steer(&[
            "--kind",
            "split_subgoal",
            "--goal-id",
            "G1",
            "--children",
            "no-such-file",
            "--evidence",
            "e",
            "--rationale",
            "r"
        ]),
        "ULW_LOOP_JSON_INPUT_INVALID"
    );
    assert_eq!(
        steer(&[
            "--kind",
            "split_subgoal",
            "--goal-id",
            "G1",
            "--children",
            "{}",
            "--evidence",
            "e",
            "--rationale",
            "r"
        ]),
        "ULW_LOOP_STEERING_JSON_ARRAY_REQUIRED"
    );
    assert_eq!(
        steer(&[
            "--kind",
            "split_subgoal",
            "--goal-id",
            "G1",
            "--children",
            r#"[{"title":"only"}]"#,
            "--evidence",
            "e",
            "--rationale",
            "r"
        ]),
        "ULW_LOOP_STEERING_CHILD_INVALID"
    );
    assert_eq!(
        steer(&[
            "--kind",
            "reorder_pending",
            "--order",
            "[1,2]",
            "--evidence",
            "e",
            "--rationale",
            "r"
        ]),
        "ULW_LOOP_STEERING_STRING_ARRAY_REQUIRED"
    );
    assert_eq!(
        steer(&[
            "--kind",
            "revise_pending_wording",
            "--goal-id",
            "G1",
            "--evidence",
            "e",
            "--rationale",
            "r"
        ]),
        "ULW_LOOP_STEERING_UPDATE_REQUIRED"
    );
    assert_eq!(
        steer(&["--kind", "annotate_ledger", "--proposals-json", "[]"]),
        "ULW_LOOP_STEERING_BATCH_CONFLICT"
    );
    assert_eq!(
        steer(&["--proposals-json", "[]"]),
        "ULW_LOOP_STEERING_BATCH_ARRAY_REQUIRED"
    );
    assert_eq!(
        steer(&["--proposals-json", "{}"]),
        "ULW_LOOP_STEERING_BATCH_ARRAY_REQUIRED"
    );
    assert_eq!(
        steer(&["--proposals-json", r#"[{"kind":5}]"#]),
        "ULW_LOOP_STEERING_BATCH_ITEM_INVALID"
    );
    assert_eq!(
        steer(&["--proposals-json", "no-such-file"]),
        "ULW_LOOP_JSON_INPUT_INVALID"
    );
    assert_eq!(revision_files(&ws), revisions);
}

#[test]
fn a_goal_alias_is_accepted_for_steering() {
    // Given a started plan with two stories.
    let ws = started_plan("- one\n- two");
    // When --goal is used instead of --goal-id.
    let done = ws.ok(&[
        "steer",
        "--kind",
        "revise_pending_wording",
        "--goal",
        "G002-two",
        "--objective",
        "Do the second thing properly",
        "--evidence",
        "e",
        "--rationale",
        "r",
    ]);
    // Then the story is found.
    assert_eq!(
        done["plan"]["goals"][1]["objective"],
        "Do the second thing properly"
    );
}
