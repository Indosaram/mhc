// senpi#2888: edit, write and read refuse an existing target that is not a regular file before opening it. Opening a
// FIFO with no peer blocks and a device may never reach end of file, so the refusal must come from the machine's stat.
use crate::tools_core_fake_machine::{ErrorMode, FakeMachine};
use maho_tools::definition::{AbortSignal, ToolCall, ToolDefinition, ToolError, ToolResult};
use maho_tools::edit::{EditToolOptions, create_edit_tool_definition};
use maho_tools::edit_core::{CoreEditToolOptions, create_core_edit_tool_definition};
use maho_tools::machine::create_tool_machine;
use maho_tools::read::{ReadToolOptions, create_read_tool_definition};
use maho_tools::read_core::{CoreReadToolOptions, create_core_read_tool_definition};
use maho_tools::write::{WriteToolOptions, create_write_tool_definition};
use maho_tools::write_core::{CoreWriteToolOptions, create_core_write_tool_definition};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// A refused call settles at once; the bound only turns a regression that blocks on the open into a failure.
const SETTLE_BOUND: std::time::Duration = std::time::Duration::from_secs(10);

async fn run(definition: &ToolDefinition, params: Value) -> Result<ToolResult, ToolError> {
    let call = (definition.execute)(ToolCall {
        id: "special-file",
        params,
        signal: AbortSignal::default(),
        on_update: None,
        context: None,
    });
    tokio::time::timeout(SETTLE_BOUND, call)
        .await
        .expect("the call settled within its bound")
}

fn make_fifo(path: &Path) {
    let status = std::process::Command::new("mkfifo")
        .arg(path)
        .status()
        .expect("run mkfifo");
    assert!(status.success(), "mkfifo exited with {status}");
}

fn fifo_root() -> (tempfile::TempDir, PathBuf) {
    let directory = tempfile::tempdir().expect("tempdir");
    let root = std::fs::canonicalize(directory.path()).expect("canonicalize tempdir");
    make_fifo(&root.join("pipe"));
    (directory, root)
}

fn assert_refused(outcome: Result<ToolResult, ToolError>, verb: &str, path: &str) {
    let error = outcome.expect_err("a special file is refused");
    assert_eq!(
        error.to_string(),
        format!("Could not {verb} file: {path}. It is a special file, not a regular file.")
    );
}

fn assert_still_fifo(path: &Path) {
    use std::os::unix::fs::FileTypeExt;
    let file_type = std::fs::symlink_metadata(path)
        .expect("the target is still there")
        .file_type();
    assert!(file_type.is_fifo(), "the FIFO was replaced: {file_type:?}");
}

#[tokio::test]
async fn edit_on_a_fifo_is_refused_at_once_and_the_target_is_untouched() {
    let (_directory, root) = fifo_root();
    let edit = create_edit_tool_definition(root.clone(), EditToolOptions::default());

    let outcome = run(
        &edit,
        json!({"path": "pipe", "edits": [{"oldText": "a", "newText": "b"}]}),
    )
    .await;

    assert_refused(outcome, "edit", "pipe");
    assert_still_fifo(&root.join("pipe"));
}

#[tokio::test]
async fn write_on_a_fifo_is_refused_at_once_and_the_target_is_untouched() {
    let (_directory, root) = fifo_root();
    let write = create_write_tool_definition(root.clone(), WriteToolOptions::default());

    let outcome = run(&write, json!({"path": "pipe", "content": "x"})).await;

    assert_refused(outcome, "write", "pipe");
    assert_still_fifo(&root.join("pipe"));
}

#[tokio::test]
async fn read_on_a_fifo_is_refused_at_once() {
    let (_directory, root) = fifo_root();
    let read = create_read_tool_definition(root.clone(), ReadToolOptions::default());

    let outcome = run(&read, json!({"path": "pipe"})).await;

    assert_refused(outcome, "read", "pipe");
    assert_still_fifo(&root.join("pipe"));
}

#[tokio::test]
async fn write_on_a_character_device_is_refused() {
    let (_directory, root) = fifo_root();
    let write = create_write_tool_definition(root, WriteToolOptions::default());

    let outcome = run(&write, json!({"path": "/dev/null", "content": "x"})).await;

    assert_refused(outcome, "write", "/dev/null");
}

/// A machine whose `/remote` is this test's FIFO root: the target exists only through the machine, so a refusal can
/// only come from the machine's own classification.
fn remote_machine(root: &Path) -> maho_tools::machine::ToolMachine {
    let fake = FakeMachine::new(HashMap::new(), ErrorMode::Fs, "linux")
        .with_read_root(PathBuf::from("/remote"), root.to_path_buf());
    create_tool_machine(Some(Arc::new(fake)), None)
}

#[tokio::test]
async fn the_tools_follow_the_configured_machines_target_type() {
    let (_directory, root) = fifo_root();
    let remote = PathBuf::from("/remote");
    assert!(!remote.join("pipe").exists());
    let edit = create_core_edit_tool_definition(
        remote.clone(),
        CoreEditToolOptions::new(remote_machine(&root)),
    );
    let write = create_core_write_tool_definition(
        remote.clone(),
        CoreWriteToolOptions::new(remote_machine(&root)),
    );
    let read =
        create_core_read_tool_definition(remote, CoreReadToolOptions::new(remote_machine(&root)));

    let edited = run(
        &edit,
        json!({"path": "pipe", "edits": [{"oldText": "a", "newText": "b"}]}),
    )
    .await;
    let written = run(&write, json!({"path": "pipe", "content": "x"})).await;
    let read_back = run(&read, json!({"path": "/remote/pipe"})).await;

    assert_refused(edited, "edit", "pipe");
    assert_refused(written, "write", "pipe");
    assert_refused(read_back, "read", "/remote/pipe");
    assert_still_fifo(&root.join("pipe"));
}
