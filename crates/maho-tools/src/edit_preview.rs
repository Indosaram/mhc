//! Port of `packages/coding-agent/src/core/tools/edit-preview.ts`.

use crate::definition::ToolError;
use crate::edit_diff::{Edit, EditDiffResult, edit_file_bytes, generate_diff_string};
use crate::fs_error_code::{machine_error_fs_code, tool_error_from_machine};
use maho_machine_ops::{OpErrorCode, open_tool_file};
use tokio::io::AsyncReadExt;

/// Compute the diff for one or more edit operations without applying them.
/// Used for preview rendering in the TUI before the tool executes.
pub async fn compute_edits_diff(
    path: &str,
    edits: &[Edit],
    cwd: &std::path::Path,
) -> Result<EditDiffResult, ToolError> {
    let absolute = crate::path_utils::resolve_to_cwd(path, cwd);
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    let mut file = match open_tool_file(&absolute, &options, None).await {
        Ok(file) => file,
        // A filesystem that did not answer says so in its message, which its io_error code alone would hide
        // (senpi#6736); a refused identity file keeps its own message (senpi#7528).
        Err(error)
            if error.is_filesystem_not_answering() || error.code == OpErrorCode::PolicyDenied =>
        {
            return Err(tool_error_from_machine(error));
        }
        Err(error) => {
            return Err(ToolError::Message(format!(
                "Could not edit file: {path}. Error code: {}.",
                machine_error_fs_code(&error)
            )));
        }
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).await?;
    preview_edits(path, &bytes, edits)
}

/// The diff the edit tool would report for a file with these bytes, or the error it would refuse them with.
pub fn preview_edits(
    path: &str,
    bytes: &[u8],
    edits: &[Edit],
) -> Result<EditDiffResult, ToolError> {
    let (applied, _) = edit_file_bytes(path, bytes, edits)?;
    Ok(generate_diff_string(
        &applied.base_content,
        &applied.new_content,
        4,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn compute_edits_diff_reports_a_missing_file_with_its_error_code() {
        let directory = tempfile::tempdir().expect("tempdir");
        let edits = [Edit {
            old_text: "a".into(),
            new_text: "b".into(),
        }];
        let error = compute_edits_diff("missing.txt", &edits, directory.path())
            .await
            .expect_err("missing");
        assert_eq!(
            error.to_string(),
            "Could not edit file: missing.txt. Error code: ENOENT."
        );
    }

    #[tokio::test]
    async fn compute_edits_diff_previews_without_writing() {
        let directory = tempfile::tempdir().expect("tempdir");
        std::fs::write(directory.path().join("f.txt"), "\u{feff}one\r\ntwo\r\n").expect("write");
        let edits = [Edit {
            old_text: "two".into(),
            new_text: "three".into(),
        }];
        let diff = compute_edits_diff("f.txt", &edits, directory.path())
            .await
            .expect("diff");
        assert_eq!(diff.first_changed_line, Some(2));
        assert!(diff.diff.contains("+2 three"));
        assert_eq!(
            std::fs::read_to_string(directory.path().join("f.txt")).expect("read"),
            "\u{feff}one\r\ntwo\r\n"
        );
    }

    #[tokio::test]
    async fn compute_edits_diff_shows_cp949_text_and_refuses_what_the_edit_refuses() {
        let directory = tempfile::tempdir().expect("tempdir");
        let file = directory.path().join("f.txt");
        std::fs::write(&file, b"\xc7\xd1\xb1\xdb\nabc\n").expect("write");
        let edit = |new_text: &str| {
            [Edit {
                old_text: "abc".into(),
                new_text: new_text.into(),
            }]
        };
        let diff = compute_edits_diff("f.txt", &edit("가"), directory.path())
            .await
            .expect("diff");
        assert_eq!(diff.diff, " 1 한글\n-2 abc\n+2 가");
        compute_edits_diff("f.txt", &edit("\u{1f600}"), directory.path())
            .await
            .expect_err("a character CP949 cannot store");
        std::fs::write(&file, b"abc\xe9\n").expect("write");
        let error = compute_edits_diff("f.txt", &edit("x"), directory.path())
            .await
            .expect_err("Latin-1");
        assert!(error.to_string().contains("first invalid byte at offset 3"));
    }
}
