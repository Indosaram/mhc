use crate::common::{SID, Workspace};
use serde_json::{Value, json};

fn ids(goals: &Value) -> Vec<String> {
    goals
        .as_array()
        .expect("goals array")
        .iter()
        .map(|goal| goal["id"].as_str().expect("goal id").to_owned())
        .collect()
}

#[test]
fn create_goals_derives_one_story_per_distinct_list_line() {
    // Given a brief with a repeated list line.
    let ws = Workspace::new();
    // When create-goals runs.
    let doc = ws.ok(&[
        "create-goals",
        "--brief",
        "- add cache\n- add metrics\n- add cache",
    ]);
    // Then there are two stories with derived ids and the three default criteria each.
    let goals = &doc["plan"]["goals"];
    assert_eq!(ids(goals), ["G001-add-cache", "G002-add-metrics"]);
    for goal in goals.as_array().expect("goals") {
        let criteria = goal["successCriteria"].as_array().expect("criteria");
        let shape: Vec<(&str, &str, bool, &str)> = criteria
            .iter()
            .map(|criterion| {
                (
                    criterion["id"].as_str().expect("id"),
                    criterion["userModel"].as_str().expect("model"),
                    criterion["essential"].as_bool().expect("essential"),
                    criterion["status"].as_str().expect("status"),
                )
            })
            .collect();
        assert_eq!(
            shape,
            [
                ("C001", "happy", true, "pending"),
                ("C002", "edge", true, "pending"),
                ("C003", "regression", false, "pending"),
            ]
        );
        assert_eq!(goal["status"], "pending");
    }
    assert_eq!(doc["summary"]["total"], 2);
    // And the first revision and a single plan_created ledger line exist on disk.
    assert!(
        ws.path()
            .join(format!(".omo/ulw-loop/{SID}/revisions/00000001.json"))
            .is_file()
    );
    let ledger = ws.ledger();
    assert_eq!(ledger.len(), 1);
    assert_eq!(ledger[0]["kind"], "plan_created");
    assert_eq!(ledger[0]["message"], "2");
    assert!(ws.state("brief.md").ends_with('\n'));
}

#[test]
fn create_goals_reads_the_brief_from_a_file_stdin_or_plain_words() {
    // Given three ways to hand over the brief.
    let ws = Workspace::new();
    ws.write("brief.txt", "- from file\n");
    // When each is used in its own session.
    let file = ws.raw(
        &[],
        &[
            "create-goals",
            "--brief-file",
            "brief.txt",
            "--session-id",
            "f",
            "--json",
        ],
    );
    let words = ws.raw(
        &[],
        &[
            "create-goals",
            "make",
            "it",
            "fast",
            "--session-id",
            "w",
            "--json",
        ],
    );
    let stdin = maho_ulw_loop::run_with(
        &maho_ulw_loop::Invocation::new(
            ws.path(),
            &[
                "create-goals",
                "--from-stdin",
                "--session-id",
                "s",
                "--json",
            ],
        )
        .with_stdin("- from stdin\n"),
    );
    // Then every one produced a story from its text.
    let first_id = |stdout: &str| {
        let doc = crate::common::parse(stdout);
        doc["plan"]["goals"][0]["id"]
            .as_str()
            .expect("id")
            .to_owned()
    };
    assert_eq!(first_id(&file.stdout), "G001-from-file");
    assert_eq!(first_id(&words.stdout), "G001-make-it-fast");
    assert_eq!(first_id(&stdin.stdout), "G001-from-stdin");
}

#[test]
fn create_goals_without_a_brief_or_with_a_bad_mode_is_refused() {
    // Given no brief text.
    let ws = Workspace::new();
    // When create-goals runs bare, and with an unknown mode.
    let missing = ws.err(&["create-goals"]);
    let mode = ws.err(&[
        "create-goals",
        "--brief",
        "- a",
        "--codex-goal-mode",
        "sideways",
    ]);
    let unreadable = ws.err(&["create-goals", "--brief-file", "no-such-file.md"]);
    // Then each failure carries its own code.
    assert_eq!(missing["code"], "ULW_LOOP_BRIEF_REQUIRED");
    assert_eq!(mode["code"], "ULW_LOOP_CODEX_GOAL_MODE_INVALID");
    assert_eq!(unreadable["code"], "ULW_LOOP_BRIEF_FILE_ERROR");
}

#[test]
fn create_goals_refuses_to_replace_a_plan_unless_forced() {
    // Given an unfinished plan.
    let ws = Workspace::new();
    let created = ws.ok(&["create-goals", "--brief", "- one"]);
    let old_revision = created["plan"]["revision"].as_u64().expect("revision");
    // When create-goals runs again without --force.
    let error = ws.err(&["create-goals", "--brief", "- two"]);
    // Then it is refused as an existing plan.
    assert_eq!(error["code"], "ULW_LOOP_PLAN_EXISTS");

    // Given the run is finished.
    let done = Workspace::new();
    done.finish_single_story_plan();
    // When create-goals runs again without --force.
    let error = done.err(&["create-goals", "--brief", "- two"]);
    // Then the refusal says the plan is complete.
    assert_eq!(error["code"], "ULW_LOOP_PLAN_EXISTS_COMPLETE");
    assert!(
        error["message"]
            .as_str()
            .expect("message")
            .contains("--session-id")
    );

    // When --force replaces the unfinished plan.
    let forced = ws.ok(&["create-goals", "--brief", "- two", "--force"]);
    // Then the revision continues and the ledger view only shows the new plan_created.
    assert_eq!(forced["plan"]["revision"], old_revision + 1);
    assert_eq!(forced["plan"]["ledgerResetRevision"], old_revision + 1);
    let ledger = ws.ledger();
    assert_eq!(ledger.len(), 1);
    assert_eq!(ledger[0]["kind"], "plan_created");
    assert_eq!(ids(&forced["plan"]["goals"]), ["G001-two"]);
}

#[test]
fn complete_goals_starts_the_first_story_then_resumes_it_without_writing() {
    // Given a fresh aggregate plan.
    let ws = Workspace::new();
    let created = ws.ok(&["create-goals", "--brief", "- add retry\n- add logging"]);
    let objective = created["plan"]["codexObjective"]
        .as_str()
        .expect("objective");
    // When complete-goals runs.
    let first = ws.ok(&["complete-goals"]);
    // Then the first story starts at attempt 1 with the plan objective as the driver objective.
    assert_eq!(first["resumed"], false);
    assert_eq!(first["goal"]["id"], "G001-add-retry");
    assert_eq!(first["goal"]["status"], "in_progress");
    assert_eq!(first["goal"]["attempt"], 1);
    assert_eq!(first["instruction"]["json"]["objective"], objective);
    assert!(
        first["instruction"]["text"]
            .as_str()
            .expect("instruction text")
            .contains(&format!("--session-id {SID}"))
    );
    let revisions = std::fs::read_dir(ws.path().join(format!(".omo/ulw-loop/{SID}/revisions")))
        .expect("revisions")
        .count();

    // When complete-goals runs a second time.
    let second = ws.ok(&["complete-goals"]);
    // Then the same story is resumed and no revision was written.
    assert_eq!(second["resumed"], true);
    assert_eq!(second["goal"]["id"], "G001-add-retry");
    let after = std::fs::read_dir(ws.path().join(format!(".omo/ulw-loop/{SID}/revisions")))
        .expect("revisions")
        .count();
    assert_eq!(revisions, after);
}

#[test]
fn complete_goals_reports_done_without_claiming_unresolved_stories_are_complete() {
    // Given a plan whose only story failed.
    let ws = Workspace::new();
    ws.ok(&["create-goals", "--brief", "- fragile step"]);
    ws.ok(&["complete-goals"]);
    ws.ok(&[
        "checkpoint",
        "--goal-id",
        "G001-fragile-step",
        "--status",
        "failed",
        "--evidence",
        "the build broke",
    ]);
    // When complete-goals runs without --retry-failed.
    let plain = ws.run(&["complete-goals"]);
    // Then nothing starts, the JSON says done, and the text names the unresolved story.
    let doc = crate::common::parse(&plain.stdout);
    assert_eq!(doc["done"], true);
    assert_eq!(doc["blocked"], false);
    let text = ws.raw(&[("PI_SESSION_ID", SID)], &["complete-goals"]);
    assert!(text.stdout.contains("G001-fragile-step"), "{}", text.stdout);
    assert!(!text.stdout.contains("every story is resolved"));
    // When --retry-failed is used.
    let retried = ws.ok(&["complete-goals", "--retry-failed"]);
    // Then the failed story starts again as attempt 2 and a goal_retried entry is written.
    assert_eq!(retried["goal"]["attempt"], 2);
    assert!(
        ws.ledger()
            .iter()
            .any(|entry| entry["kind"] == "goal_retried")
    );
}

#[test]
fn record_evidence_rejects_a_bad_status_and_an_unknown_criterion() {
    // Given a started story.
    let ws = Workspace::new();
    ws.ok(&["create-goals", "--brief", "- add retry"]);
    ws.ok(&["complete-goals"]);
    // When the status is not pass, fail or blocked.
    let bad_status = ws.err(&[
        "record-evidence",
        "--goal-id",
        "G001-add-retry",
        "--criterion-id",
        "C001",
        "--status",
        "maybe",
        "--evidence",
        "unsure",
    ]);
    // Then it is an invalid status.
    assert_eq!(bad_status["code"], "ULW_LOOP_EVIDENCE_STATUS_INVALID");
    // When the criterion does not exist.
    let unknown = ws.err(&[
        "record-evidence",
        "--goal-id",
        "G001-add-retry",
        "--criterion-id",
        "C099",
        "--status",
        "pass",
        "--evidence",
        "seen",
    ]);
    // Then the error names it in its details.
    assert_eq!(unknown["code"], "ULW_LOOP_CRITERION_NOT_FOUND");
    assert_eq!(unknown["details"]["criterionId"], "C099");
    assert_eq!(unknown["details"]["goalId"], "G001-add-retry");
    // And the other required values each have their own code.
    let required = |args: &[&str]| ws.err(args)["code"].as_str().expect("code").to_owned();
    assert_eq!(required(&["record-evidence"]), "ULW_LOOP_GOAL_ID_REQUIRED");
    assert_eq!(
        required(&["record-evidence", "--goal-id", "G001-add-retry"]),
        "ULW_LOOP_CRITERION_ID_REQUIRED"
    );
}

#[test]
fn record_evidence_updates_the_criterion_and_writes_a_typed_ledger_entry() {
    // Given a started story.
    let ws = Workspace::new();
    ws.ok(&["create-goals", "--brief", "- add retry"]);
    ws.ok(&["complete-goals"]);
    // When evidence is recorded as pass, then as fail with notes.
    let passed = ws.ok(&[
        "record-evidence",
        "--goal-id",
        "G001-add-retry",
        "--criterion-id",
        "C001",
        "--status",
        "pass",
        "--evidence",
        "  curl ok @tree:abc123  ",
    ]);
    let failed = ws.ok(&[
        "record-evidence",
        "--goal-id",
        "G001-add-retry",
        "--criterion-id",
        "C001",
        "--status",
        "fail",
        "--evidence",
        "regressed",
        "--notes",
        "flaky on CI",
    ]);
    // Then the evidence is trimmed, the status follows, and the ledger kinds track the status.
    assert_eq!(
        passed["criterion"]["capturedEvidence"],
        "curl ok @tree:abc123"
    );
    assert_eq!(passed["ledgerEntry"]["kind"], "evidence_captured");
    assert_eq!(passed["ledgerEntry"]["before"]["status"], "pending");
    assert_eq!(passed["ledgerEntry"]["after"]["prevStatus"], "pending");
    assert_eq!(failed["criterion"]["status"], "fail");
    assert_eq!(failed["criterion"]["notes"], "flaky on CI");
    assert_eq!(failed["ledgerEntry"]["kind"], "criterion_failed");
    assert_eq!(failed["ledgerEntry"]["after"]["prevStatus"], "pass");
    assert_eq!(failed["summary"]["criteria"]["fail"], 1);
}

#[test]
fn add_goal_appends_a_story_with_default_criteria_and_criteria_lists_them() {
    // Given a one-story plan.
    let ws = Workspace::new();
    ws.ok(&["create-goals", "--brief", "- first thing"]);
    // When add-goal runs.
    let added = ws.ok(&[
        "add-goal",
        "--title",
        "Second thing",
        "--objective",
        "Do the second thing",
    ]);
    // Then the story is appended with a derived id, pending, with three criteria.
    assert_eq!(added["goal"]["id"], "G002-second-thing");
    assert_eq!(added["goal"]["status"], "pending");
    assert_eq!(
        added["goal"]["successCriteria"]
            .as_array()
            .expect("criteria")
            .len(),
        3
    );
    assert!(
        ws.ledger()
            .iter()
            .any(|entry| entry["kind"] == "goal_added")
    );
    // And the criteria command lists them.
    let listed = ws.ok(&["criteria", "--goal-id", "G002-second-thing"]);
    assert_eq!(listed["criteria"].as_array().expect("criteria").len(), 3);
    let missing = ws.err(&["add-goal", "--title", "No objective"]);
    assert_eq!(missing["code"], "ULW_LOOP_ARGUMENT_MISSING");
    let unknown = ws.err(&["criteria", "--goal-id", "G404"]);
    assert_eq!(unknown["code"], "ULW_LOOP_GOAL_NOT_FOUND");
}

#[test]
fn a_story_added_by_hand_to_goals_json_is_visible_to_status() {
    // Given a plan whose goals.json was edited to add a story without bumping the revision.
    let ws = Workspace::new();
    let created = ws.ok(&["create-goals", "--brief", "- first thing"]);
    let mut plan = created["plan"].clone();
    let mut extra = plan["goals"][0].clone();
    extra["id"] = json!("G099-by-hand");
    plan["goals"].as_array_mut().expect("goals").push(extra);
    ws.write(
        &format!(".omo/ulw-loop/{SID}/goals.json"),
        &format!("{plan:#}\n"),
    );
    // When status runs.
    let status = ws.ok(&["status"]);
    // Then the hand-added story is part of the plan.
    assert_eq!(
        ids(&status["plan"]["goals"]),
        ["G001-first-thing", "G099-by-hand"]
    );
}

#[test]
fn a_ledger_that_names_a_missing_story_blocks_every_mutation() {
    // Given a ledger line recording a story the plan does not contain.
    let ws = Workspace::new();
    ws.ok(&["create-goals", "--brief", "- first thing"]);
    let path = format!(".omo/ulw-loop/{SID}/ledger.jsonl");
    let mut ledger = ws.read(&path);
    ledger.push_str(
        "{\"at\":\"2026-01-01T00:00:00.000Z\",\"kind\":\"goal_added\",\"goalId\":\"G7\"}\n",
    );
    ws.write(&path, &ledger);
    // When a command that writes runs.
    let error = ws.err(&["complete-goals"]);
    // Then the truncated projection is refused and names the story.
    assert_eq!(error["code"], "ULW_LOOP_PROJECTION_TRUNCATED");
    assert_eq!(error["details"]["missingGoalIds"], json!(["G7"]));
}

#[test]
fn status_reports_the_evidence_root_the_attempt_dir_and_runnable_next_actions() {
    // Given a started story.
    let ws = Workspace::new();
    ws.ok(&["create-goals", "--brief", "- add retry"]);
    ws.ok(&["complete-goals"]);
    // When status runs.
    let status = ws.ok(&["status"]);
    // Then it points at the evidence directories and every next action is a runnable command.
    assert_eq!(status["evidenceRoot"], format!(".omo/evidence/ulw/{SID}"));
    assert_eq!(
        status["currentAttemptDir"],
        format!(".omo/evidence/ulw/{SID}/G001-add-retry/a1")
    );
    let actions = status["nextActions"].as_array().expect("next actions");
    assert!(!actions.is_empty());
    assert!(actions.iter().all(|action| {
        let text = action.as_str().expect("text");
        text.contains(&format!("--session-id {SID}"))
    }));
    assert_eq!(status["summary"]["in_progress"], 1);
}

#[test]
fn status_text_lists_stories_with_an_active_marker_and_a_criteria_summary() {
    // Given a two-story plan with the first story started.
    let ws = Workspace::new();
    ws.ok(&["create-goals", "--brief", "- one\n- two"]);
    ws.ok(&["complete-goals"]);
    // When status runs without --json.
    let text = ws.raw(&[("PI_SESSION_ID", SID)], &["status"]).stdout;
    // Then the active story is starred and the summary counts criteria.
    assert!(text.starts_with("ulw-loop status\n"), "{text}");
    assert!(
        text.contains("* G001-one [in_progress] one (criteria: 0/3)"),
        "{text}"
    );
    assert!(
        text.contains("- G002-two [pending] two (criteria: 0/3)"),
        "{text}"
    );
    assert!(
        text.contains("summary: 2 stories, criteria: 0/6 pass"),
        "{text}"
    );
}

#[test]
fn status_warns_when_a_passing_criterion_names_an_old_git_tree() {
    // Given a git repository whose HEAD tree is the empty tree.
    let ws = Workspace::new();
    let git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(ws.path())
            .status()
            .expect("git runs");
        assert!(status.success(), "git {args:?}");
    };
    git(&["init", "-q"]);
    git(&["commit", "-q", "--allow-empty", "-m", "init"]);
    ws.ok(&["create-goals", "--brief", "- add retry"]);
    ws.ok(&["complete-goals"]);
    let record = |evidence: &str| {
        ws.ok(&[
            "record-evidence",
            "--goal-id",
            "G001-add-retry",
            "--criterion-id",
            "C001",
            "--status",
            "pass",
            "--evidence",
            evidence,
        ]);
    };
    // When a criterion passed at some other tree.
    record("works @tree:deadbeef");
    let stale = ws.ok(&["status"]);
    // Then status warns about it.
    let warnings = stale["warnings"].as_array().expect("warnings");
    assert_eq!(warnings.len(), 1);
    assert!(
        warnings[0]
            .as_str()
            .expect("text")
            .starts_with("evidence_tree_mismatch:")
    );
    // When the evidence is recorded again at the current (empty) tree.
    record("works @tree:4b825dc");
    let fresh = ws.ok(&["status"]);
    // Then the warning is gone.
    assert!(fresh.get("warnings").is_none(), "{fresh}");
}
