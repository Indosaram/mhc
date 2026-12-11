use crate::common::{SID, Workspace};
use maho_ulw_loop::steer::directive::{apply_prompt, scan};
use maho_ulw_loop::store::SessionPaths;
use serde_json::json;
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(5);

fn prompt_with(directive: &serde_json::Value) -> String {
    format!("Also please adjust the plan.\nOMO_ULW_LOOP_STEER: {directive}\nThanks.")
}

fn add_docs_directive() -> serde_json::Value {
    json!({
        "kind": "add_subgoal",
        "title": "Write docs",
        "objective": "Document the retry flag",
        "evidence": "the user asked for it in the prompt",
        "rationale": "the request adds scope"
    })
}

#[test]
fn a_directive_is_found_with_its_json_and_stamped_with_the_prompt_source() {
    // Given a prompt that carries one directive between other sentences.
    let prompt = prompt_with(&add_docs_directive());
    // When the prompt is scanned.
    let found = scan(&prompt);
    // Then one directive is found and its proposal is stamped for dedupe and audit.
    assert_eq!(found.directives.len(), 1);
    assert!(found.malformed.is_empty());
    let directive = &found.directives[0];
    assert!(!directive.batch);
    assert!(directive.text.starts_with("OMO_ULW_LOOP_STEER: {"));
    assert!(!directive.text.contains("Thanks."));
    let proposal = &directive.proposals[0];
    assert_eq!(proposal["kind"], "add_subgoal");
    assert_eq!(proposal["source"], "user_prompt_submit");
    assert_eq!(proposal["directiveText"], directive.text);
    assert_eq!(
        proposal["promptSignature"]
            .as_str()
            .expect("signature")
            .len(),
        64
    );
}

#[test]
fn an_array_directive_is_a_batch_with_one_signature_per_proposal() {
    // Given a directive whose JSON is an array of two proposals.
    let prompt =
        r#"OMO_ULW_LOOP_STEER: [{"kind":"annotate_ledger"},{"kind":"annotate_ledger"}] and more"#;
    // When the prompt is scanned.
    let found = scan(prompt);
    // Then it is one batch directive whose proposals have different signatures.
    assert_eq!(found.directives.len(), 1);
    let directive = &found.directives[0];
    assert!(directive.batch);
    assert_eq!(directive.proposals.len(), 2);
    assert_ne!(
        directive.proposals[0]["promptSignature"],
        directive.proposals[1]["promptSignature"]
    );
}

#[test]
fn every_documented_alias_is_a_directive_and_the_source_is_forced() {
    // Given one prompt per alias the skill documents, each carrying a proposal that names its own
    // source.
    for name in [
        "omo.ulw-loop.steer",
        "omo ulw-loop steer",
        "ulw-loop steer",
        "OMO_ULW_LOOP_STEER",
    ] {
        let prompt =
            format!("please {name}: {{\"kind\":\"annotate_ledger\",\"source\":\"agent\"}} thanks");
        // When the prompt is scanned.
        let found = scan(&prompt);
        // Then exactly one directive is found under the name as typed, and its source is the
        // prompt's.
        assert!(found.malformed.is_empty(), "{name}: {found:?}");
        assert_eq!(found.directives.len(), 1, "{name}");
        let directive = &found.directives[0];
        assert!(directive.text.starts_with(&format!("{name}:")), "{name}");
        assert_eq!(directive.proposals[0]["source"], "user_prompt_submit");
    }
    // And a mention of the CLI subcommand without a colon is not a directive.
    let mention = scan("run mhc ulw-loop steer --session-id x");
    assert!(mention.directives.is_empty() && mention.malformed.is_empty());
}

#[test]
fn several_directives_in_one_prompt_are_all_found_in_order() {
    // Given a prompt with two directives.
    let prompt = format!(
        "{}\nand later\n{}",
        r#"OMO_ULW_LOOP_STEER: {"kind":"annotate_ledger","evidence":"one"}"#,
        r#"OMO_ULW_LOOP_STEER: {"kind":"annotate_ledger","evidence":"two"}"#,
    );
    // When the prompt is scanned.
    let found = scan(&prompt);
    // Then both are found, in the order they were typed.
    let evidence: Vec<&str> = found
        .directives
        .iter()
        .map(|directive| {
            directive.proposals[0]["evidence"]
                .as_str()
                .expect("evidence")
        })
        .collect();
    assert_eq!(evidence, ["one", "two"]);
}

#[test]
fn a_name_without_usable_json_is_malformed_and_a_bare_mention_is_ignored() {
    // Given prompts with a broken directive, a directive without JSON, and a plain mention.
    let broken = scan("OMO_ULW_LOOP_STEER: {\"kind\": ");
    let no_json = scan("OMO_ULW_LOOP_STEER: please add a story");
    let mention = scan("the OMO_ULW_LOOP_STEER variable is described in the skill");
    // When they are scanned.
    // Then the first two are reported as malformed and the mention is not a directive at all.
    assert_eq!(broken.malformed.len(), 1);
    assert!(broken.directives.is_empty());
    assert_eq!(no_json.malformed.len(), 1);
    assert!(mention.directives.is_empty() && mention.malformed.is_empty());
}

#[test]
fn a_prompt_without_directives_touches_no_files_even_without_a_plan() {
    // Given a directory with no ulw-loop state.
    let ws = Workspace::new();
    let paths = SessionPaths::new(ws.path(), SID);
    // When an ordinary prompt is applied.
    let reports = apply_prompt(&paths, "just continue with the task", WAIT).expect("no error");
    // Then there is nothing to report and nothing was created.
    assert!(reports.is_empty());
    assert!(!ws.path().join(".omo").exists());
}

#[test]
fn a_directive_without_a_plan_is_reported_as_a_missing_plan() {
    // Given a directory with no plan.
    let ws = Workspace::new();
    let paths = SessionPaths::new(ws.path(), SID);
    // When a prompt carries a directive.
    let error = apply_prompt(&paths, &prompt_with(&add_docs_directive()), WAIT)
        .expect_err("there is no plan to steer");
    // Then the missing plan is reported and no state directory appears.
    assert_eq!(error.code, "ULW_LOOP_PLAN_MISSING");
    assert!(!ws.path().join(".omo/ulw-loop").exists());
}

#[test]
fn an_applied_directive_is_recorded_with_the_prompt_source_and_not_applied_twice() {
    // Given a started plan.
    let ws = Workspace::new();
    ws.ok(&["create-goals", "--brief", "- add retry"]);
    ws.ok(&["complete-goals"]);
    let paths = SessionPaths::new(ws.path(), SID);
    let prompt = prompt_with(&add_docs_directive());
    // When the prompt is applied.
    let first = apply_prompt(&paths, &prompt, WAIT).expect("applied");
    // Then the proposal is accepted and the ledger records its source and directive text.
    assert_eq!(first.len(), 1);
    assert!(first[0].accepted && !first[0].deduped, "{first:?}");
    assert_eq!(
        ws.ok(&["status"])["plan"]["goals"]
            .as_array()
            .expect("goals")
            .len(),
        2
    );
    let entry = ws
        .ledger()
        .into_iter()
        .find(|entry| entry["kind"] == "steering_accepted")
        .expect("a steering entry");
    assert_eq!(entry["steering"]["source"], "user_prompt_submit");
    assert!(
        entry["steering"]["directiveText"]
            .as_str()
            .expect("directive text")
            .starts_with("OMO_ULW_LOOP_STEER:")
    );
    // When the same prompt is applied again.
    let second = apply_prompt(&paths, &prompt, WAIT).expect("second");
    // Then it is deduped and no story is added.
    assert!(second[0].accepted && second[0].deduped);
    assert_eq!(
        ws.ok(&["status"])["plan"]["goals"]
            .as_array()
            .expect("goals")
            .len(),
        2
    );
}

#[test]
fn a_rejected_directive_reports_its_reasons_and_changes_no_story() {
    // Given a started plan and a directive without evidence.
    let ws = Workspace::new();
    ws.ok(&["create-goals", "--brief", "- add retry"]);
    ws.ok(&["complete-goals"]);
    let paths = SessionPaths::new(ws.path(), SID);
    let mut directive = add_docs_directive();
    directive["evidence"] = json!("");
    // When the prompt is applied.
    let reports = apply_prompt(&paths, &prompt_with(&directive), WAIT).expect("applied");
    // Then the report says why and the plan keeps its one story.
    assert!(!reports[0].accepted);
    assert!(
        reports[0]
            .rejected_reasons
            .iter()
            .any(|reason| reason.contains("evidence"))
    );
    assert_eq!(
        ws.ok(&["status"])["plan"]["goals"]
            .as_array()
            .expect("goals")
            .len(),
        1
    );
}

#[test]
fn a_malformed_directive_is_reported_and_never_applied() {
    // Given a started plan and a prompt whose directive has broken JSON.
    let ws = Workspace::new();
    ws.ok(&["create-goals", "--brief", "- add retry"]);
    ws.ok(&["complete-goals"]);
    let paths = SessionPaths::new(ws.path(), SID);
    // When the prompt is applied.
    let reports = apply_prompt(&paths, "OMO_ULW_LOOP_STEER: {\"kind\": ", WAIT).expect("reported");
    // Then the report carries the parse failure.
    assert_eq!(reports.len(), 1);
    assert!(!reports[0].accepted);
    assert!(reports[0].rejected_reasons[0].contains("could not be parsed"));
}
