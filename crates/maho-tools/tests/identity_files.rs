// senpi#7528: the file tools refuse a protected identity file, including a hard link to it, before they read or
// overwrite it, and report the refusal itself rather than a wrapped error code.
use maho_machine_ops::with_device_identity_directory;
use maho_tools::definition::{AbortSignal, ToolCall, ToolDefinition, ToolError, ToolResult};
use maho_tools::edit::{EditToolOptions, create_edit_tool_definition};
use maho_tools::grep::engine::{GrepEngineRequest, GrepMode};
use maho_tools::grep::{GrepToolOptions, create_grep_tool_definition, rg_engine};
use maho_tools::write::{WriteToolOptions, create_write_tool_definition};
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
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

#[tokio::test]
async fn grep_over_a_parent_skips_the_identity_directory_and_its_aliases() {
    // Given: the identity (inside svc/) and its hard link alias.txt both hold the word, as does a normal file
    let (_directory, root, service, _identity) = identity_root();
    std::fs::write(root.join("plain.txt"), "device in a normal file\n").expect("write plain");
    let grep = create_grep_tool_definition(root, GrepToolOptions::default());

    // When
    let outcome = with_device_identity_directory(
        Some(service),
        run(&grep, json!({"pattern": "device", "path": "."})),
    )
    .await;

    // Then: the normal file matches and nothing comes from the identity or its alias
    let text = serde_json::to_string(&outcome.expect("grep over the parent succeeds").content)
        .expect("json");
    assert!(text.contains("plain.txt"), "{text}");
    assert!(!text.contains("device-identity"), "{text}");
    assert!(!text.contains("svc"), "{text}");
    assert!(!text.contains("alias.txt"), "{text}");
}

#[tokio::test]
async fn the_rg_engine_neither_opens_nor_numbers_an_identity_or_its_alias() {
    // Given: svc/ holds the identity and a notes file, alias.txt hard-links the identity, and plain files sort around it
    let (_directory, root, service, identity) = identity_root();
    std::fs::write(
        service.join("notes.txt"),
        "device in the service directory\n",
    )
    .expect("write notes");
    for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
        std::fs::write(root.join(name), "device in a normal file\n").expect("write plain");
    }
    // rg fails a whole search on a file it cannot read, so an identity nobody may read shows whether rg opens it.
    // chmod 000 does not stop uid 0: run as root, the identity stays readable and this would pass without showing
    // that, so it fails instead.
    assert!(
        !nix::unistd::geteuid().is_root(),
        "run this test as an unprivileged user: chmod 000 does not stop root from reading the identity, so as root it \
         cannot show that the rg engine never opens it"
    );
    std::fs::set_permissions(&identity, std::fs::Permissions::from_mode(0o0))
        .expect("lock the identity");
    let cwd = root.to_string_lossy().into_owned();
    let request = GrepEngineRequest {
        pattern: "device".into(),
        cwd: cwd.clone(),
        paths: vec![cwd],
        mode: Some(GrepMode::Files),
        ..Default::default()
    };
    let first_page = GrepEngineRequest {
        max_count: Some(2),
        ..request.clone()
    };

    // When: the rg engine is driven directly, as the tool does for a pattern the native engine rejects
    let (whole, page) = with_device_identity_directory(Some(service), async {
        (
            rg_engine::search(request, &AbortSignal::default()).await,
            rg_engine::search(first_page, &AbortSignal::default()).await,
        )
    })
    .await;

    // Then: only the plain files are walked and searched, and the identity is never opened
    let whole = whole.expect("the search never opens the unreadable identity");
    let names: Vec<_> = whole
        .file_counts
        .iter()
        .map(|file| file.path.as_str())
        .collect();
    assert_eq!(names, ["a.txt", "b.txt", "c.txt", "d.txt"]);
    assert_eq!(
        (whole.files_searched, whole.files_total, whole.resume_after),
        (4, Some(4), None)
    );
    // The hidden alias sorts before the stop point and shifts neither the walk position nor the resume cursor.
    let page = page.expect("the capped search never opens the unreadable identity");
    assert!(page.limit_reached);
    assert_eq!(
        (page.files_searched, page.files_total, page.resume_after),
        (2, Some(4), Some("b.txt".to_owned()))
    );
}
