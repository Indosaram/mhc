use crate::common::{SID, Workspace};
use maho_ulw_loop::store::{SessionPaths, acquire_lock};
use maho_ulw_loop::{Invocation, run_with};
use std::time::Duration;

#[test]
fn concurrent_evidence_recordings_are_all_kept() {
    // Given a plan with nine criteria.
    let ws = Workspace::new();
    ws.ok(&["create-goals", "--brief", "- one\n- two\n- three"]);
    let goals = ["G001-one", "G002-two", "G003-three"];
    let criteria = ["C001", "C002", "C003"];
    let targets: Vec<(&str, &str)> = goals
        .iter()
        .flat_map(|goal| criteria.iter().map(move |criterion| (*goal, *criterion)))
        .take(8)
        .collect();
    // When eight threads each record a different criterion at the same time.
    let root = ws.path();
    let codes: Vec<i32> = std::thread::scope(|scope| {
        let handles: Vec<_> = targets
            .iter()
            .map(|&(goal, criterion)| {
                scope.spawn(move || {
                    let args = [
                        "record-evidence",
                        "--goal-id",
                        goal,
                        "--criterion-id",
                        criterion,
                        "--status",
                        "pass",
                        "--evidence",
                        "recorded in parallel",
                        "--session-id",
                        SID,
                        "--json",
                    ];
                    run_with(&Invocation::new(root, &args)).code
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("worker thread"))
            .collect()
    });
    // Then every call succeeded, all eight criteria pass, and the ledger has eight evidence entries.
    assert_eq!(codes, vec![0; 8]);
    let status = ws.ok(&["status"]);
    assert_eq!(status["summary"]["criteria"]["pass"], 8);
    let evidence_entries = ws
        .ledger()
        .iter()
        .filter(|entry| entry["kind"] == "evidence_captured")
        .count();
    assert_eq!(evidence_entries, 8);
}

#[test]
fn a_held_lock_makes_a_mutation_time_out_with_the_lock_path() {
    // Given a plan and a lock held by this process.
    let ws = Workspace::new();
    ws.ok(&["create-goals", "--brief", "- one"]);
    let paths = SessionPaths::new(ws.path(), SID);
    let _held = acquire_lock(&paths, Duration::from_secs(5)).expect("take the lock");
    // When a mutation runs with a short wait.
    let invocation = Invocation::new(
        ws.path(),
        &["complete-goals", "--session-id", SID, "--json"],
    )
    .with_lock_wait(Duration::from_millis(100));
    let outcome = run_with(&invocation);
    // Then it fails with a lock timeout that names the lock file.
    assert_eq!(outcome.code, 1);
    let doc = crate::common::parse(&outcome.stdout);
    assert_eq!(doc["error"]["code"], "ULW_LOOP_LOCK_TIMEOUT");
    assert!(
        doc["error"]["message"]
            .as_str()
            .expect("message")
            .contains(".state.lock")
    );
}

#[test]
fn the_lock_record_is_removed_when_the_mutation_ends() {
    // Given a plan.
    let ws = Workspace::new();
    ws.ok(&["create-goals", "--brief", "- one"]);
    // When a mutation has run.
    ws.ok(&["complete-goals"]);
    // Then no lock record is left behind.
    let record = ws.path().join(format!(".omo/ulw-loop/{SID}/.state.lock"));
    assert!(!record.exists());
}

#[test]
fn a_lock_record_carries_the_pid_token_and_lease_while_held() {
    // Given a lock taken on a plan directory.
    let ws = Workspace::new();
    ws.ok(&["create-goals", "--brief", "- one"]);
    let paths = SessionPaths::new(ws.path(), SID);
    let held = acquire_lock(&paths, Duration::from_secs(5)).expect("take the lock");
    // When the record is read while the lock is held.
    let record: serde_json::Value =
        serde_json::from_str(&ws.state(".state.lock")).expect("lock record is JSON");
    // Then it names this process, a token and a lease about thirty seconds ahead.
    assert_eq!(record["pid"], std::process::id());
    assert!(
        record["token"]
            .as_str()
            .is_some_and(|token| !token.is_empty())
    );
    let lease = record["leaseUntil"].as_i64().expect("lease");
    let now = now_millis();
    assert!(
        lease > now && lease <= now + 31_000,
        "lease {lease} now {now}"
    );
    drop(held);
    assert!(
        !ws.path()
            .join(format!(".omo/ulw-loop/{SID}/.state.lock"))
            .exists()
    );
}

fn now_millis() -> i64 {
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock after the epoch");
    i64::try_from(elapsed.as_millis()).expect("fits")
}
