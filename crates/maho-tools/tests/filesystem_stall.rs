// senpi#6736: a file tool whose filesystem lookup goes unanswered fails the call naming the path; the silence is
// never read as a missing file, and no further spelling or write is attempted after it.
use crate::tools_core_fake_machine::{ErrorMode, FakeMachine};
use maho_tools::definition::{AbortSignal, ToolCall, ToolDefinition, ToolError, ToolResult};
use maho_tools::edit::{EditToolOptions, create_edit_tool_definition};
use maho_tools::ls::{LsToolOptions, create_ls_tool_definition};
use maho_tools::machine::{ToolMachine, create_tool_machine};
use maho_tools::read::{ReadToolOptions, create_read_tool_definition};
use maho_tools::write_core::{CoreWriteToolOptions, create_core_write_tool_definition};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;

fn stalled_machine() -> (Arc<FakeMachine>, ToolMachine) {
    let fake =
        Arc::new(FakeMachine::new(HashMap::new(), ErrorMode::Fs, "linux").with_stalled_lookups());
    let machine = create_tool_machine(Some(fake.clone()), None);
    (fake, machine)
}

async fn run(definition: &ToolDefinition, params: Value) -> Result<ToolResult, ToolError> {
    (definition.execute)(ToolCall {
        id: "stalled-lookup",
        params,
        signal: AbortSignal::default(),
        on_update: None,
        context: None,
    })
    .await
}

#[tokio::test]
async fn ls_names_the_unanswered_path_instead_of_reporting_it_missing() {
    let directory = tempfile::tempdir().expect("tempdir");
    let (_fake, machine) = stalled_machine();
    let ls = create_ls_tool_definition(
        directory.path().to_path_buf(),
        LsToolOptions {
            machine: Some(machine),
            ..Default::default()
        },
    );

    let error = run(&ls, json!({"path": "held"}))
        .await
        .expect_err("an unanswered lookup fails the call");

    let message = error.to_string();
    assert!(
        message.contains("the filesystem did not answer"),
        "{message}"
    );
    assert!(
        message.contains(&directory.path().join("held").display().to_string()),
        "{message}"
    );
    assert!(!message.contains("Path not found"), "{message}");
}

#[tokio::test]
async fn read_stops_probing_spellings_once_a_lookup_goes_unanswered() {
    let directory = tempfile::tempdir().expect("tempdir");
    let (fake, machine) = stalled_machine();
    let read = create_read_tool_definition(
        directory.path().to_path_buf(),
        ReadToolOptions {
            machine: Some(machine),
            folder: None,
            ..Default::default()
        },
    );

    let error = run(&read, json!({"path": "Screenshot 9.41.00 AM.png"}))
        .await
        .expect_err("an unanswered lookup fails the call");

    let message = error.to_string();
    assert!(
        message.contains("the filesystem did not answer"),
        "{message}"
    );
    assert_eq!(fake.call_log(), vec!["files.stat"]);
}

#[tokio::test]
async fn edit_reports_the_unanswered_path_not_its_io_error_code() {
    let directory = tempfile::tempdir().expect("tempdir");
    let (_fake, machine) = stalled_machine();
    let edit = create_edit_tool_definition(
        directory.path().to_path_buf(),
        EditToolOptions {
            machine: Some(machine),
            ..Default::default()
        },
    );

    let error = run(
        &edit,
        json!({"path": "held.txt", "edits": [{"oldText": "a", "newText": "b"}]}),
    )
    .await
    .expect_err("an unanswered lookup fails the call");

    let message = error.to_string();
    assert!(
        message.starts_with("Could not edit file: held.txt. "),
        "{message}"
    );
    assert!(
        message.contains("the filesystem did not answer"),
        "{message}"
    );
    assert!(!message.contains("Error code: io_error"), "{message}");
}

#[tokio::test]
async fn write_fails_on_an_unanswered_baseline_before_it_writes() {
    let directory = tempfile::tempdir().expect("tempdir");
    let (fake, machine) = stalled_machine();
    let write = create_core_write_tool_definition(
        directory.path().to_path_buf(),
        CoreWriteToolOptions::new(machine),
    );

    let error = run(&write, json!({"path": "held.txt", "content": "x"}))
        .await
        .expect_err("an unanswered lookup fails the call");

    let message = error.to_string();
    assert!(
        message.contains("the filesystem did not answer"),
        "{message}"
    );
    // The special-file probe stats first (senpi#2888); a stat the filesystem leaves unanswered lets the call through
    // to the baseline read, which fails it.
    assert_eq!(fake.call_log(), vec!["files.stat", "files.read"]);
    assert!(!directory.path().join("held.txt").exists());
}
