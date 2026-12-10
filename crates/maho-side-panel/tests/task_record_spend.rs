//! task-integration.md §2.4 test 6: the side panel reads the spend and activity that maho-task
//! writes into its task records.
use maho_side_panel::tasks::read_tasks;
use maho_task::TaskRecord;
use maho_task::record::StateDir;

#[test]
fn given_a_running_task_record_written_by_maho_task_then_the_panel_reads_spend_and_activity() {
    let dir = tempfile::tempdir().expect("tmp");
    let mut record: TaskRecord = serde_json::from_value(serde_json::json!({
        "id": "Probe", "agent": "task", "description": "probe", "status": "running",
        "model": null, "thinking": null, "model_source": "parent", "session_id": "child",
        "cwd": "/", "background": true, "pid": null, "exit_code": null, "error": null,
        "runs": 1, "started_at_ms": 1, "finished_at_ms": null
    }))
    .expect("record");
    record.owner_session = Some("parent".into());
    record.cost_usd = Some(0.15);
    record.turns = Some(2);
    record.activity = Some("bash cargo test".into());
    StateDir::new(dir.path()).save(&record).expect("save");

    let updates = read_tasks(dir.path(), Some("parent")).expect("read");
    assert_eq!(updates.len(), 1);
    let update = &updates[0];
    assert_eq!(update.cost, Some(0.15));
    assert_eq!(update.activity.as_deref(), Some("bash cargo test"));
}
