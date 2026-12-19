use maho_ext_api::ToolResultEvent;
use maho_ext_rules::rules::{
    finder::{hephaestus_variant_file_for_model, is_hephaestus_candidate_enabled},
    project_root::find_project_root,
    tool_paths::extract_tool_paths,
    truncator::{BudgetRule, truncate_budget, truncate_rule},
};
#[test]
fn missing_root_marker_terminates_at_filesystem_root() {
    let dir = tempfile::tempdir().unwrap();
    assert!(find_project_root(dir.path(), Some(&[".nonexistent-marker-senpi"])).is_none());
}
#[test]
fn root_discovery_finds_nearest_marker() {
    let dir = tempfile::tempdir().unwrap();
    let nested = dir.path().join("nested");
    std::fs::create_dir(&nested).unwrap();
    std::fs::write(dir.path().join("Cargo.toml"), "").unwrap();
    assert_eq!(
        find_project_root(&nested, None),
        Some(canonical(dir.path()))
    );
}
/// Long-name canonical path without the Windows `\\?\` prefix, as `find_project_root` reports it.
fn canonical(path: &std::path::Path) -> std::path::PathBuf {
    let path = std::fs::canonicalize(path).expect("canonical path");
    path.to_str()
        .and_then(|text| text.strip_prefix(r"\\?\"))
        .map(std::path::PathBuf::from)
        .unwrap_or(path)
}
#[test]
fn missing_start_returns_none() {
    let dir = tempfile::tempdir().unwrap();
    assert!(find_project_root(&dir.path().join("missing"), None).is_none());
}
#[test]
fn small_rule_is_not_truncated() {
    let result = truncate_rule("a😀", 3, "r");
    assert_eq!(
        (
            result.body.as_str(),
            result.original_length,
            result.truncated
        ),
        ("a😀", 3, false)
    );
}
#[test]
fn truncation_notice_survives_smaller_than_notice_budget() {
    let result = truncate_rule("abcdef", 1, "r");
    assert!(result.truncated);
    assert!(result.body.ends_with("r]"));
}
#[test]
fn hephaestus_gpt6_variant_is_selected_and_never_truncated() {
    assert_eq!(
        hephaestus_variant_file_for_model(Some("OpenAI/GPT-6-Codex")),
        "gpt-6.md"
    );
    assert_eq!(
        hephaestus_variant_file_for_model(Some("gpt-5.6-codex")),
        "gpt-5.6.md"
    );
    assert_eq!(hephaestus_variant_file_for_model(None), "gpt-5.5.md");
    assert!(is_hephaestus_candidate_enabled(
        "bundled-rules/hephaestus/gpt-6.md",
        Some("gpt-6")
    ));
    assert!(!is_hephaestus_candidate_enabled(
        "bundled-rules/hephaestus/gpt-5.5.md",
        Some("gpt-6")
    ));
    let result = truncate_rule(
        "long hephaestus instruction",
        1,
        "bundled-rules/hephaestus/gpt-6.md",
    );
    assert!(!result.truncated);
    assert_eq!(result.body, "long hephaestus instruction");
}
#[test]
fn budget_drops_rule_when_notice_cannot_fit() {
    let result = truncate_budget(
        &[BudgetRule {
            body: "abcdef".into(),
            relative_path: "r".into(),
        }],
        1,
    );
    assert!(result.is_empty());
}
#[test]
fn failed_tool_result_has_no_paths() {
    let event = ToolResultEvent {
        tool_name: "read".into(),
        tool_call_id: "c".into(),
        input: serde_json::json!({"path":"file"}),
        content: vec![],
        details: None,
        is_error: true,
        usage: None,
    };
    assert!(extract_tool_paths(&event, std::path::Path::new("/workspace")).is_empty());
}
#[test]
fn read_paths_are_resolved_and_deduplicated() {
    let event = ToolResultEvent {
        tool_name: "read".into(),
        tool_call_id: "c".into(),
        input: serde_json::json!({"path":"file"}),
        content: vec![],
        details: Some(serde_json::json!({"filePath":"/workspace/file"})),
        is_error: false,
        usage: None,
    };
    assert_eq!(
        extract_tool_paths(&event, std::path::Path::new("/workspace")),
        vec![std::path::PathBuf::from("/workspace/file")]
    );
}
fn apply_patch_event(input: serde_json::Value) -> ToolResultEvent {
    ToolResultEvent {
        tool_name: "apply_patch".into(),
        tool_call_id: "c".into(),
        input,
        content: vec![],
        details: None,
        is_error: false,
        usage: None,
    }
}
#[test]
fn apply_patch_collects_added_updated_and_moved_targets_but_not_deleted() {
    let patch = "*** Begin Patch\n*** Add File: src/new.rs\n+fn a() {}\n*** Update File: src/old.rs\n*** Move to: src/renamed.rs\n@@\n-a\n+b\n*** Delete File: src/gone.rs\n*** Update File: /abs/kept.rs\r\n@@\n-x\n+y\n*** Add File: src/new.rs\n+dup\n*** End Patch";
    assert_eq!(
        extract_tool_paths(
            &apply_patch_event(serde_json::json!({ "input": patch })),
            std::path::Path::new("/workspace")
        ),
        vec![
            std::path::PathBuf::from("/workspace/src/new.rs"),
            std::path::PathBuf::from("/workspace/src/renamed.rs"),
            std::path::PathBuf::from("/abs/kept.rs"),
        ]
    );
}
#[test]
fn apply_patch_move_after_another_header_does_not_rename_it() {
    let patch = "*** Begin Patch\n*** Update File: a.rs\n*** Delete File: b.rs\n*** Move to: c.rs\n*** End Patch";
    assert_eq!(
        extract_tool_paths(
            &apply_patch_event(serde_json::json!({ "input": patch })),
            std::path::Path::new("/workspace")
        ),
        vec![std::path::PathBuf::from("/workspace/a.rs")]
    );
}
#[test]
fn malformed_apply_patch_input_has_no_paths() {
    for input in [
        serde_json::json!({ "input": "not a patch at all\n*** Add File:   \n*** Move to: x.rs" }),
        serde_json::json!({ "input": 42 }),
        serde_json::json!("*** Add File: raw.rs"),
        serde_json::Value::Null,
    ] {
        assert!(
            extract_tool_paths(
                &apply_patch_event(input.clone()),
                std::path::Path::new("/workspace")
            )
            .is_empty(),
            "{input}"
        );
    }
}
#[test]
fn apply_patch_result_files_win_over_headers_and_skip_deletes() {
    let mut event = apply_patch_event(serde_json::json!({
        "input": "*** Begin Patch\n*** Add File: header-only.rs\n+x\n*** End Patch"
    }));
    event.details = Some(serde_json::json!({"result": {
        "appliedFiles": ["kept.rs", "gone.rs", "moved/dest.rs"],
        "details": {"appliedOperations": [
            {"operationIndex": 0, "preview": {"filePath": "kept.rs", "operation": "update"}},
            {"operationIndex": 1, "preview": {"filePath": "gone.rs", "operation": "delete"}},
            {"operationIndex": 2, "preview": {"filePath": "src.rs", "movePath": "moved/dest.rs", "operation": "update"}}
        ]}
    }}));
    assert_eq!(
        extract_tool_paths(&event, std::path::Path::new("/workspace")),
        vec![
            std::path::PathBuf::from("/workspace/kept.rs"),
            std::path::PathBuf::from("/workspace/moved/dest.rs"),
        ]
    );
    event.details = Some(serde_json::json!({"result": {"appliedFiles": []}}));
    assert!(extract_tool_paths(&event, std::path::Path::new("/workspace")).is_empty());
}
