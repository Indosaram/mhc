use maho_tools::{
    definition::*,
    edit::{EditOperations, EditToolOptions, create_edit_tool_definition},
    edit_diff::*,
};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;

/// Runs one replacement on a file with these bytes; returns the outcome and the bytes the file has afterwards.
async fn edit_bytes(
    before: &[u8],
    old: &str,
    new: &str,
) -> (Result<ToolResult, ToolError>, Vec<u8>) {
    edit_bytes_with(EditToolOptions::default(), before, old, new).await
}

async fn edit_bytes_with(
    options: EditToolOptions,
    before: &[u8],
    old: &str,
    new: &str,
) -> (Result<ToolResult, ToolError>, Vec<u8>) {
    let temp = tempfile::tempdir().expect("tempdir");
    let file = temp.path().join("sample.txt");
    std::fs::write(&file, before).expect("write sample");
    let tool = create_edit_tool_definition(temp.path().into(), options);
    let outcome = (tool.execute)(ToolCall {
        id: "edit-bytes",
        params: json!({"path": "sample.txt", "edits": [{"oldText": old, "newText": new}]}),
        signal: AbortSignal::default(),
        on_update: None,
        context: None,
    })
    .await;
    (outcome, std::fs::read(&file).expect("read sample"))
}

#[test]
fn upstream_edit_function_goldens() {
    let fixtures: Value = serde_json::from_str(include_str!("golden/tools-edit.json")).unwrap();
    for fixture in fixtures.as_array().unwrap() {
        let args = fixture["args"].as_array().unwrap();
        let result = match fixture["export"].as_str().unwrap() {
            "generateDiffString" => serde_json::to_value(generate_diff_string(
                args[0].as_str().unwrap(),
                args[1].as_str().unwrap(),
                4,
            ))
            .unwrap(),
            "generateUnifiedPatch" => json!(generate_unified_patch(
                args[0].as_str().unwrap(),
                args[1].as_str().unwrap(),
                args[2].as_str().unwrap(),
                4
            )),
            "applyEditsToNormalizedContent" => {
                let edits: Vec<Edit> = serde_json::from_value(args[1].clone()).unwrap();
                let result = apply_edits_to_normalized_content(
                    args[0].as_str().unwrap(),
                    &edits,
                    args[2].as_str().unwrap(),
                )
                .unwrap();
                json!({"baseContent":result.base_content,"newContent":result.new_content})
            }
            "normalizeForFuzzyMatch" => json!(normalize_for_fuzzy_match(args[0].as_str().unwrap())),
            other => panic!("unexpected fixture {other}"),
        };
        assert_eq!(result, fixture["result"], "{}", fixture["export"]);
    }
}

#[tokio::test]
async fn multi_hunk_edit_matches_upstream_diff() {
    let temp = tempfile::tempdir().unwrap();
    let fixtures: Value = serde_json::from_str(include_str!("golden/tools-edit.json")).unwrap();
    let before = fixtures[0]["args"][0].as_str().unwrap();
    tokio::fs::write(temp.path().join("sample.txt"), before)
        .await
        .unwrap();
    let tool = create_edit_tool_definition(temp.path().into(), EditToolOptions::default());
    let result = (tool.execute)(ToolCall { id:"edit-qa", params:json!({"path":"sample.txt","edits":[{"oldText":"one\n","newText":"ONE\n"},{"oldText":"twelve\n","newText":"TWELVE\n"}]}),signal:AbortSignal::default(),on_update:None,context:None }).await.unwrap();
    let details = result.details.unwrap();
    assert_eq!(details["diff"], fixtures[0]["result"]["diff"]);
    assert_eq!(details["patch"], fixtures[1]["result"]);
    assert_eq!(
        tokio::fs::read_to_string(temp.path().join("sample.txt"))
            .await
            .unwrap(),
        fixtures[0]["args"][1].as_str().unwrap()
    );
    println!("{}", details["diff"].as_str().unwrap());
}

#[test]
fn original_offsets_and_overlaps_are_enforced() {
    let result = apply_edits_to_normalized_content(
        "first second",
        &[
            Edit {
                old_text: "first".into(),
                new_text: "second".into(),
            },
            Edit {
                old_text: "second".into(),
                new_text: "third".into(),
            },
        ],
        "a",
    )
    .unwrap();
    assert_eq!(result.new_content, "second third");
    let error = apply_edits_to_normalized_content(
        "abcdef",
        &[
            Edit {
                old_text: "abc".into(),
                new_text: "x".into(),
            },
            Edit {
                old_text: "bc".into(),
                new_text: "y".into(),
            },
        ],
        "a",
    )
    .unwrap_err();
    assert!(error.to_string().contains("overlap"));
}

#[tokio::test]
async fn cp949_edit_stores_korean_as_cp949_and_keeps_every_other_byte() {
    let (outcome, after) = edit_bytes(b"\xc7\xd1\xb1\xdb\r\nabc\r\n", "abc", "가나").await;
    let details = outcome.unwrap().details.unwrap();
    assert!(details["diff"].as_str().unwrap().contains("한글"));
    assert_eq!(after, b"\xc7\xd1\xb1\xdb\r\n\xb0\xa1\xb3\xaa\r\n");
}

#[tokio::test]
async fn cp949_edit_matches_korean_text() {
    let (outcome, after) = edit_bytes(b"abc\n\xb0\xa1\nxyz\n", "가", "나").await;
    outcome.unwrap();
    assert_eq!(after, b"abc\n\xb3\xaa\nxyz\n");
}

#[tokio::test]
async fn gbk_file_that_passes_the_cp949_guess_keeps_every_untouched_byte() {
    let (outcome, after) = edit_bytes(b"\xc4\xe3\xba\xc3\nabc\n", "abc", "xyz").await;
    outcome.unwrap();
    assert_eq!(after, b"\xc4\xe3\xba\xc3\nxyz\n");
}

#[tokio::test]
async fn utf16_edit_keeps_byte_order_and_mark() {
    let (outcome, after) = edit_bytes(b"\xff\xfe\x5c\xd5\r\0\n\0a\0\r\0\n\0", "a", "가\nb").await;
    outcome.unwrap();
    assert_eq!(
        after,
        b"\xff\xfe\x5c\xd5\r\0\n\0\x00\xac\r\0\n\0b\0\r\0\n\0"
    );
    let (outcome, after) = edit_bytes(b"\xfe\xff\xd5\x5c\0\n\0a", "a", "가").await;
    outcome.unwrap();
    assert_eq!(after, b"\xfe\xff\xd5\x5c\0\n\xac\x00");
}

#[tokio::test]
async fn character_missing_from_cp949_fails_the_edit_and_leaves_the_file() {
    let before = b"\xc7\xd1\xb1\xdb\r\nabc\r\n";
    let (outcome, after) = edit_bytes(before, "abc", "\u{1f600}").await;
    let error = outcome.unwrap_err().to_string();
    assert!(
        error.contains("CP949") && error.contains("U+1F600"),
        "{error}"
    );
    assert_eq!(after, before);
}

#[tokio::test]
async fn text_of_unknown_encoding_is_refused_and_left_alone() {
    for (before, old, offset) in [
        (b"caf\xe9\n".as_slice(), "caf", 3),
        (b"abc\n\x00\x9f\x92\x96\xff\n".as_slice(), "abc", 5),
        // UTF-16 with an odd number of bytes
        (b"\xff\xfea\0b".as_slice(), "a", 0),
    ] {
        let (outcome, after) = edit_bytes(before, old, "x").await;
        let error = outcome.unwrap_err().to_string();
        assert!(
            error.contains(&format!("first invalid byte at offset {offset}")),
            "{error}"
        );
        assert_eq!(after, before);
    }
}

struct Utf8OnlyOperations;

impl EditOperations for Utf8OnlyOperations {
    fn read_file<'a>(&'a self, path: &'a Path) -> ToolFuture<'a, Vec<u8>> {
        Box::pin(async move { Ok(std::fs::read(path)?) })
    }
    fn write_file<'a>(&'a self, path: &'a Path, content: &'a str) -> ToolFuture<'a, ()> {
        Box::pin(async move { Ok(std::fs::write(path, content)?) })
    }
    fn access<'a>(&'a self, _: &'a Path) -> ToolFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn custom_operations_write_utf8_only() {
    let options = || EditToolOptions {
        operations: Some(Arc::new(Utf8OnlyOperations)),
        ..EditToolOptions::default()
    };
    let (outcome, after) = edit_bytes_with(options(), "한 abc\n".as_bytes(), "abc", "x").await;
    outcome.unwrap();
    assert_eq!(after, "한 x\n".as_bytes());
    let before = b"\xc7\xd1\xb1\xdb\nabc\n";
    let (outcome, after) = edit_bytes_with(options(), before, "abc", "x").await;
    assert!(outcome.unwrap_err().to_string().contains("only UTF-8"));
    assert_eq!(after, before);
}

#[tokio::test]
async fn edit_keeps_the_ending_of_every_untouched_line() {
    for (before, old, new, expected) in [
        (
            "one\r\ntwo\nthree\r\n",
            "two",
            "TWO",
            "one\r\nTWO\nthree\r\n",
        ),
        // A lone CR and a last line without a newline
        (
            "one\rtwo\r\nthree\nfour",
            "three",
            "3",
            "one\rtwo\r\n3\nfour",
        ),
        // An added line takes the file's first ending
        (
            "one\r\ntwo\nthree\n",
            "two\n",
            "two\nnew\n",
            "one\r\ntwo\nnew\r\nthree\n",
        ),
        // Joining two lines
        ("one\r\ntwo\nthree\r\n", "two\n", "2", "one\r\n2three\r\n"),
        // The kept brace is the first one, although a line diff could keep either
        ("a\n}\r\nb\n}\nc\n", "b\n}\n", "", "a\n}\r\nc\n"),
        // A fuzzy match rewrites only the matched line
        (
            "\u{feff}\u{201c}a\u{201d}  \n\u{201c}b\u{201d}\r\n",
            "\"b\"",
            "c",
            "\u{feff}\u{201c}a\u{201d}  \nc\r\n",
        ),
    ] {
        let (outcome, after) = edit_bytes(before.as_bytes(), old, new).await;
        outcome.unwrap();
        assert_eq!(String::from_utf8(after).unwrap(), expected, "{before:?}");
    }
}
