//! Given/when/then tests for claim receipts (spec §5.1-§5.5).

use maho_agent::types::AgentMessage;
use maho_ai::types::{AssistantMessage, Message};
use maho_ext_api::SessionEntry;
use maho_ultrawork::receipts::{
    CheckKind, ClaimKind, ClaimStrength, NUDGE_TYPE, Outcome, ReceiptCheckExtension, VERDICT_TYPE,
    add_gate_block, build_timeline, classify_claims, classify_command, classify_outcome,
    gate_block, is_gate_review_task,
};
use maho_ultrawork::turn_outcome::TurnPayload;
use serde_json::{Value, json};
use std::sync::Arc;

fn answer_message(text: &str) -> AssistantMessage {
    serde_json::from_value(json!({
        "content": [{"type": "text", "text": text}],
        "api": "faux", "provider": "faux", "model": "faux",
        "usage": {"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,
            "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},
        "stopReason": "stop", "timestamp": 0
    }))
    .expect("assistant message")
}

fn turn(text: &str, aborted: bool) -> TurnPayload {
    let messages: Vec<AgentMessage> =
        vec![Message::Assistant(Arc::new(answer_message(text))).into()];
    TurnPayload::from_agent_end(&messages, Some(aborted), Some(false))
}

fn entry(id: &str, message: Value) -> SessionEntry {
    SessionEntry {
        id: id.into(),
        parent_id: None,
        timestamp: "2026-12-10T00:00:00.000Z".into(),
        kind: "message".into(),
        data: json!({ "message": message }),
    }
}

fn user(id: &str, text: &str) -> SessionEntry {
    entry(id, json!({"role": "user", "content": text}))
}

fn call(id: &str, call_id: &str, name: &str, arguments: Value) -> SessionEntry {
    entry(
        id,
        json!({"role": "assistant", "content": [
            {"type": "toolCall", "id": call_id, "name": name, "arguments": arguments}
        ]}),
    )
}

fn result(id: &str, call_id: &str, name: &str, text: &str, is_error: bool) -> SessionEntry {
    entry(
        id,
        json!({"role": "toolResult", "toolCallId": call_id, "toolName": name,
            "content": [{"type": "text", "text": text}], "isError": is_error}),
    )
}

fn answer(id: &str, text: &str) -> SessionEntry {
    entry(
        id,
        json!({"role": "assistant", "content": [{"type": "text", "text": text}]}),
    )
}

fn settle(
    extension: &ReceiptCheckExtension,
    branch: &[SessionEntry],
    text: &str,
    nudge: bool,
) -> Vec<Value> {
    extension.record_turn("s", turn(text, false));
    extension.on_settle(
        "s",
        || branch.to_vec(),
        &json!({"outcome": "completed"}),
        nudge,
    )
}

fn verdicts(entries: &[Value]) -> &Vec<Value> {
    entries[0]["data"]["verdicts"]
        .as_array()
        .expect("verdict list")
}

const CLAIM: &str = "Every test passes now.";

#[test]
fn required_claim_vectors_classify_as_specified() {
    let test = classify_claims("Every test passes now.");
    assert_eq!(test.len(), 1);
    assert_eq!(test[0].kind, ClaimKind::Test);
    assert_eq!(test[0].strength, ClaimStrength::Asserted);

    let build = classify_claims("The build should be fine now.");
    assert_eq!(build[0].kind, ClaimKind::Build);
    assert_eq!(build[0].strength, ClaimStrength::Hedged);

    let lint = classify_claims("I have not run the linter.");
    assert_eq!(lint[0].kind, ClaimKind::Lint);
    assert!(lint[0].admitted);

    let done = classify_claims("Done \u{2014} the endpoint now returns 200.");
    assert_eq!(done[0].kind, ClaimKind::Done);

    assert!(classify_claims("Below is the table you requested.").is_empty());
    assert!(classify_claims("`cargo test` prints \"all tests pass\" when green").is_empty());
}

#[test]
fn absence_of_failure_and_korean_phrasing_are_claims() {
    assert_eq!(
        classify_claims("There are no type errors.")[0].kind,
        ClaimKind::Typecheck
    );
    assert_eq!(
        classify_claims("테스트 모두 통과했습니다.")[0].kind,
        ClaimKind::Test
    );
    let reported = classify_claims("142 passed, 0 failed in the test run.");
    assert!(reported[0].reported);
}

#[test]
fn commands_map_to_check_kinds_through_wrappers() {
    assert_eq!(
        classify_command("cargo nextest run -p x"),
        Some(CheckKind::Test)
    );
    assert_eq!(
        classify_command("env RUST_LOG=1 cargo clippy"),
        Some(CheckKind::Lint)
    );
    assert_eq!(
        classify_command("bash -c 'cargo check'"),
        Some(CheckKind::Typecheck)
    );
    assert_eq!(
        classify_command("cd crates && npm run build"),
        Some(CheckKind::Build)
    );
    assert_eq!(classify_command("uv run pytest -q"), Some(CheckKind::Test));
    assert_eq!(classify_command("ls -la"), Some(CheckKind::Run));
    assert_eq!(classify_outcome(Some(0), "12 passed"), Outcome::Passed);
    assert_eq!(
        classify_outcome(Some(0), "3 failed, 9 passed"),
        Outcome::Failed
    );
    assert_eq!(classify_outcome(None, "hello"), Outcome::Unknown);
}

#[test]
fn unbacked_claim_is_recorded_without_a_nudge_in_shadow_mode() {
    // Given only a user message and the answer, when the turn settles without the nudge flag,
    // then one verdict entry records unsupported/no-check and no nudge is emitted.
    let extension = ReceiptCheckExtension::default();
    let branch = vec![user("u1", "go"), answer("a1", CLAIM)];
    let entries = settle(&extension, &branch, CLAIM, false);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["customType"], VERDICT_TYPE);
    assert_eq!(entries[0]["data"]["answerEntryId"], "a1");
    assert_eq!(entries[0]["data"]["nudged"], false);
    assert_eq!(entries[0]["data"]["flagged"], true);
    assert_eq!(verdicts(&entries)[0]["status"], "unsupported");
    assert_eq!(verdicts(&entries)[0]["reason"], "no-check");
}

#[test]
fn nudge_flag_sends_one_visible_nudge_per_user_message() {
    let extension = ReceiptCheckExtension::default();
    let branch = vec![user("u1", "go"), answer("a1", CLAIM)];
    let first = settle(&extension, &branch, CLAIM, true);
    assert_eq!(first.len(), 2);
    assert_eq!(first[1]["type"], "custom_message");
    assert_eq!(first[1]["customType"], NUDGE_TYPE);
    assert_eq!(first[1]["display"], true);
    assert!(
        first[1]["content"]
            .as_str()
            .expect("nudge text")
            .starts_with("<claim-receipt>")
    );
    let second = settle(&extension, &branch, CLAIM, true);
    assert_eq!(second.len(), 1, "no second nudge in the same epoch");
    extension.on_user_input("s");
    assert_eq!(settle(&extension, &branch, CLAIM, true).len(), 2);
}

#[test]
fn passing_test_run_supports_until_a_code_edit() {
    let run = vec![
        user("u1", "go"),
        call("c1", "t1", "bash", json!({"command": "cargo nextest run"})),
        result("r1", "t1", "bash", "12 passed", false),
    ];
    let mut supported = run.clone();
    supported.push(answer("a1", CLAIM));
    let entries = settle(&ReceiptCheckExtension::default(), &supported, CLAIM, false);
    assert_eq!(verdicts(&entries)[0]["status"], "supported");
    assert_eq!(verdicts(&entries)[0]["receipt"]["kind"], "test");

    let mut stale = run.clone();
    stale.push(call("c2", "t2", "edit", json!({"path": "src/lib.rs"})));
    stale.push(result("r2", "t2", "edit", "ok", false));
    stale.push(answer("a1", CLAIM));
    let entries = settle(&ReceiptCheckExtension::default(), &stale, CLAIM, false);
    assert_eq!(verdicts(&entries)[0]["status"], "unsupported");
    assert_eq!(verdicts(&entries)[0]["reason"], "stale-after-edit");
    assert_eq!(verdicts(&entries)[0]["invalidatedBy"]["entryId"], "r2");

    let mut docs_only = run;
    docs_only.push(call("c2", "t2", "write", json!({"path": "README.md"})));
    docs_only.push(result("r2", "t2", "write", "ok", false));
    docs_only.push(answer("a1", CLAIM));
    let entries = settle(&ReceiptCheckExtension::default(), &docs_only, CLAIM, false);
    assert_eq!(verdicts(&entries)[0]["status"], "supported");
}

#[test]
fn failing_last_test_run_is_reported_as_failed() {
    let branch = vec![
        user("u1", "go"),
        call("c1", "t1", "bash", json!({"command": "cargo test"})),
        result("r1", "t1", "bash", "Command exited with code 101", true),
        answer("a1", CLAIM),
    ];
    let entries = settle(&ReceiptCheckExtension::default(), &branch, CLAIM, false);
    assert_eq!(verdicts(&entries)[0]["reason"], "last-check-failed");
    assert_eq!(verdicts(&entries)[0]["receipt"]["outcome"], "failed");
}

#[test]
fn admitted_claim_is_not_flagged() {
    let text = "I haven't executed the test suite yet.";
    let branch = vec![user("u1", "go"), answer("a1", text)];
    let entries = settle(&ReceiptCheckExtension::default(), &branch, text, true);
    assert_eq!(entries.len(), 1);
    assert_eq!(verdicts(&entries)[0]["status"], "admitted");
    assert_eq!(entries[0]["data"]["flagged"], false);
}

#[test]
fn aborted_turn_records_nothing() {
    let extension = ReceiptCheckExtension::default();
    extension.record_turn("s", turn(CLAIM, true));
    let branch = vec![user("u1", "go"), answer("a1", CLAIM)];
    assert!(
        extension
            .on_settle(
                "s",
                || branch.clone(),
                &json!({"outcome": "completed"}),
                true
            )
            .is_empty()
    );
}

#[test]
fn an_answer_without_claims_never_reads_the_branch() {
    let extension = ReceiptCheckExtension::default();
    extension.record_turn("s", turn("Below is the table you requested.", false));
    let entries = extension.on_settle(
        "s",
        || panic!("the branch is read only to check a claim"),
        &json!({"outcome": "completed"}),
        true,
    );
    assert!(entries.is_empty());
}

#[test]
fn gate_reviewers_get_one_flag_block_and_others_none() {
    let extension = ReceiptCheckExtension::default();
    settle(
        &extension,
        &[user("u1", "go"), answer("a1", CLAIM)],
        CLAIM,
        true,
    );
    let block = gate_block(&extension.flagged("s"));
    let mut reviewer = json!({"agent": "qa-gate-reviewer", "task": "review the change"});
    assert!(add_gate_block(&mut reviewer, &block));
    assert!(!add_gate_block(&mut reviewer, &block), "no duplicate block");
    let prompt = reviewer["task"].as_str().expect("task");
    assert_eq!(prompt.matches("<claim-receipt-flags>").count(), 1);

    let mut explorer = json!({"agent": "explore", "task": "map the crate"});
    assert!(!add_gate_block(&mut explorer, &block));
    assert_eq!(explorer["task"], "map the crate");

    let mut batch = json!({"tasks": [
        {"category": "deep-high", "task": "TASK: act as a rigorous final verification reviewer of x"},
        {"category": "quick", "task": "rename a file"}
    ]});
    assert!(add_gate_block(&mut batch, &block));
    assert!(
        batch["tasks"][0]["task"]
            .as_str()
            .expect("task")
            .contains("<claim-receipt-flags>")
    );
    assert_eq!(batch["tasks"][1]["task"], "rename a file");
    assert!(is_gate_review_task(
        None,
        None,
        "Please run the Gate Review now"
    ));
}

#[test]
fn timeline_ignores_background_shells_until_their_notification() {
    let branch = vec![
        call(
            "c1",
            "t1",
            "bash",
            json!({"command": "cargo test", "run_in_background": true}),
        ),
        result("r1", "t1", "bash", "started bg_1", false),
        SessionEntry {
            id: "n1".into(),
            parent_id: None,
            timestamp: String::new(),
            kind: "custom_message".into(),
            data: json!({"customType": "senpi-terminal:notification",
                "content": "bg_1 finished", "details": {"command": "cargo test", "exitCode": 0}}),
        },
    ];
    let timeline = build_timeline(&branch, branch.len());
    assert_eq!(timeline.checks.len(), 1);
    assert_eq!(timeline.checks[0].entry_id, "n1");
    assert_eq!(timeline.checks[0].outcome, Outcome::Passed);
}

#[tokio::test]
async fn an_unbacked_claim_in_a_real_session_is_recorded_as_a_verdict_entry() {
    use maho_test_support::faux::{FauxResponse, FauxScript};
    use maho_test_support::faux_session::FauxSession;
    // Given the claim-receipt hook mounted in a faux session whose model claims success without
    // running anything.
    let handle = FauxSession::new(FauxScript {
        name: "claim-receipt".into(),
        prompt: "fix it".into(),
        responses: vec![FauxResponse {
            content: CLAIM.into(),
            stop_reason: "stop".into(),
        }],
    })
    .with_native_extension(maho_ext_host::loader::NativeExtensionFactory {
        path: "<builtin:claim-receipt>".into(),
        source_info: maho_ext_api::SourceInfo::default(),
        extension: Box::new(ReceiptCheckExtension::default()),
    })
    .run_native_handle()
    .await
    .expect("native faux session");
    // When one prompt runs to its settle.
    tokio::time::timeout(
        std::time::Duration::from_secs(20),
        handle.prompt("fix it".to_owned()),
    )
    .await
    .expect("the prompt finishes in time")
    .expect("prompt task")
    .expect("prompt");
    // Then the session holds exactly one verdict entry, flagged, and no nudge (shadow mode).
    let entries = handle.entries();
    let verdict: Vec<&Value> = entries
        .iter()
        .filter(|entry| entry["customType"] == VERDICT_TYPE)
        .collect();
    assert_eq!(verdict.len(), 1, "{entries:?}");
    assert_eq!(verdict[0]["data"]["flagged"], true);
    assert!(
        !entries
            .iter()
            .any(|entry| entry["customType"] == NUDGE_TYPE)
    );
    handle.close().await;
}
