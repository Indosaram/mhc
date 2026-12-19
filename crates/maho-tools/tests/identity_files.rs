// senpi#7528: the file tools refuse a protected identity file, including a hard link to it, before they read or
// overwrite it, and report the refusal itself rather than a wrapped error code.
use maho_machine_ops::with_device_identity_directory;
use maho_tools::definition::{AbortSignal, ToolCall, ToolDefinition, ToolError, ToolResult};
use maho_tools::edit::{EditToolOptions, create_edit_tool_definition};
use maho_tools::grep::{GrepToolOptions, create_grep_tool_definition};
use maho_tools::write::{WriteToolOptions, create_write_tool_definition};
use serde_json::{Value, json};
use std::path::PathBuf;

const IDENTITY_TEXT: &str = "{\"kind\":\"device\",\"v\":1}\n";

async fn run(definition: &ToolDefinition, params: Value) -> Result<ToolResult, ToolError> {
    (definition.execute)(ToolCall {
        id: "identity",
        params,
        signal: AbortSignal::default(),
        on_update: None,
        context: None,
    })
    .await
}

/// A device-service state directory with its identity file and a hard link to it named like an ordinary file.
fn identity_root() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
    let directory = tempfile::tempdir().expect("tempdir");
    let root = std::fs::canonicalize(directory.path()).expect("canonicalize tempdir");
    let service = root.join("svc");
    std::fs::create_dir(&service).expect("mkdir svc");
    let identity = service.join("device-identity.json");
    std::fs::write(&identity, IDENTITY_TEXT).expect("write identity");
    std::fs::hard_link(&identity, root.join("alias.txt")).expect("hard link");
    (directory, root, service, identity)
}

#[tokio::test]
async fn edit_reports_the_identity_refusal_and_leaves_the_file_alone() {
    let (_directory, root, service, identity) = identity_root();
    let edit = create_edit_tool_definition(root, EditToolOptions::default());

    let outcome = with_device_identity_directory(
        Some(service),
        run(
            &edit,
            json!({"path": "alias.txt", "edits": [{"oldText": "device", "newText": "x"}]}),
        ),
    )
    .await;

    let error = outcome.expect_err("a protected identity is refused");
    assert_eq!(
        error.to_string(),
        format!("IDENTITY_FILE_REFUSED {}", identity.display())
    );
    assert_eq!(
        std::fs::read_to_string(&identity).expect("read identity"),
        IDENTITY_TEXT
    );
}

#[tokio::test]
async fn write_fails_on_the_identity_baseline_before_it_writes() {
    let (_directory, root, service, identity) = identity_root();
    let write = create_write_tool_definition(root, WriteToolOptions::default());

    let outcome = with_device_identity_directory(
        Some(service),
        run(
            &write,
            json!({"path": "alias.txt", "content": "overwritten"}),
        ),
    )
    .await;

    let error = outcome.expect_err("a protected identity is refused");
    assert_eq!(
        error.to_string(),
        format!("IDENTITY_FILE_REFUSED {}", identity.display())
    );
    assert_eq!(
        std::fs::read_to_string(&identity).expect("read identity"),
        IDENTITY_TEXT
    );
}

#[tokio::test]
async fn grep_refuses_an_identity_root_and_its_directory() {
    let (_directory, root, service, identity) = identity_root();
    let grep = create_grep_tool_definition(root, GrepToolOptions::default());

    let (file, dir) = with_device_identity_directory(Some(service.clone()), async {
        (
            run(&grep, json!({"pattern": "device", "path": "alias.txt"})).await,
            run(&grep, json!({"pattern": "device", "path": "svc"})).await,
        )
    })
    .await;

    assert_eq!(
        file.expect_err("an identity alias is refused").to_string(),
        format!("IDENTITY_FILE_REFUSED {}", identity.display())
    );
    assert_eq!(
        dir.expect_err("an identity directory is refused")
            .to_string(),
        format!("IDENTITY_FILE_REFUSED {}", service.display())
    );
}
