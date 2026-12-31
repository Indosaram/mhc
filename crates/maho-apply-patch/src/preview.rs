use crate::{
    patch_diff::{create_patch_diff, create_patch_diff_from_rows},
    patch_replace::replace_chunks,
    types::{ApplyPatchOperation, ApplyPatchPreview, ApplyPatchPreviewFile, ParsedPatch},
    workspace::resolve_patch_path,
};
use maho_tools::text_encoding::{TextEncoding, decode_text};
use std::{borrow::Cow, path::Path};
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PatchFileSnapshot {
    pub exists: bool,
    pub content: String,
    pub binary: bool,
    pub bytes: Option<Vec<u8>>,
    /// How the file stores `content`.
    pub encoding: TextEncoding,
    /// Whether the text starts with U+FEFF, which `content` leaves out.
    pub bom: bool,
}
impl PatchFileSnapshot {
    /// The file bytes for `content` in the encoding of this file, with its byte order mark.
    ///
    /// SAFETY-DIVERGENCE(senpi gpt-apply-patch/apply.ts): upstream drops the byte order mark, and refuses CP949 and
    /// UTF-16 text as binary.
    pub(crate) fn encode(&self, content: &str, path: &str) -> Result<Vec<u8>, String> {
        let text = if self.bom {
            Cow::Owned(format!("\u{feff}{content}"))
        } else {
            Cow::Borrowed(content)
        };
        self.encoding.encode(&text).map_err(|character| {
            format!(
                "apply_patch cannot update {path}: it is stored as {}, which has no code for '{character}' (U+{:04X}), so the file was not changed. Leave that character out or convert the file to UTF-8 first.",
                self.encoding.detected_name(),
                u32::from(character)
            )
        })
    }
}
fn io_error_from_machine_op(error: maho_machine_ops::MachineOpError) -> std::io::Error {
    let kind = match error.fs_code.as_deref() {
        Some("ENOENT") => std::io::ErrorKind::NotFound,
        Some("EACCES" | "EPERM") => std::io::ErrorKind::PermissionDenied,
        Some("EEXIST") => std::io::ErrorKind::AlreadyExists,
        Some("ENOTDIR") => std::io::ErrorKind::NotADirectory,
        Some("EISDIR") => std::io::ErrorKind::IsADirectory,
        _ => match error.code {
            maho_machine_ops::OpErrorCode::NotFound => std::io::ErrorKind::NotFound,
            maho_machine_ops::OpErrorCode::PermissionDenied => std::io::ErrorKind::PermissionDenied,
            _ => std::io::ErrorKind::Other,
        },
    };
    std::io::Error::new(kind, error.message)
}
/// Opens through the identity guard, so a patch can neither read nor replace a device identity file (senpi#7528).
pub async fn read_patch_file_snapshot(path: &Path) -> Result<PatchFileSnapshot, std::io::Error> {
    use tokio::io::AsyncReadExt;
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    let mut file = match maho_machine_ops::open_tool_file(path, &options, None).await {
        Ok(file) => file,
        Err(error) if error.code == maho_machine_ops::OpErrorCode::NotFound => {
            return Ok(PatchFileSnapshot::default());
        }
        Err(error) => return Err(io_error_from_machine_op(error)),
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).await?;
    let text = decode_text(&bytes)
        .ok()
        .filter(|decoded| !decoded.text.contains('\0'))
        .map(|decoded| {
            let unmarked = decoded.text.strip_prefix('\u{feff}');
            PatchFileSnapshot {
                exists: true,
                content: unmarked.unwrap_or(&decoded.text).into(),
                encoding: decoded.encoding,
                bom: unmarked.is_some(),
                ..Default::default()
            }
        });
    Ok(text.unwrap_or_else(|| PatchFileSnapshot {
        exists: true,
        binary: true,
        bytes: Some(bytes),
        ..Default::default()
    }))
}
/// The file a move writes to, or `None` when `destination` is the source file itself: the same path, another spelling
/// of it (letter case, a linked directory) or a second link to it.
pub(crate) async fn read_move_destination(
    source: &Path,
    destination: &Path,
) -> Result<Option<PatchFileSnapshot>, std::io::Error> {
    if destination == source {
        return Ok(None);
    }
    let snapshot = read_patch_file_snapshot(destination).await?;
    let same_file = snapshot.exists
        && maho_machine_ops::is_same_file(source, destination)
            .await
            .map_err(|error| std::io::Error::other(error.message))?;
    Ok((!same_file).then_some(snapshot))
}
pub fn build_patch_preview_file(
    hunk: &ParsedPatch,
    source: &PatchFileSnapshot,
    new_content: &str,
    destination: Option<&PatchFileSnapshot>,
) -> ApplyPatchPreviewFile {
    let (path, move_path, operation) = match hunk {
        ParsedPatch::Add { file_path, .. } => (
            file_path,
            None,
            if source.exists {
                ApplyPatchOperation::Update
            } else {
                ApplyPatchOperation::Add
            },
        ),
        ParsedPatch::Delete { file_path } => (file_path, None, ApplyPatchOperation::Delete),
        ParsedPatch::Update {
            file_path,
            move_path,
            ..
        } => (file_path, move_path.clone(), ApplyPatchOperation::Update),
    };
    if source.binary || destination.is_some_and(|destination| destination.binary) {
        return ApplyPatchPreviewFile {
            file_path: path.clone(),
            move_path: move_path.filter(|path| !path.is_empty()),
            operation,
            binary: Some(true),
            diff: String::new(),
            patch: None,
            added: 0,
            removed: 0,
        };
    }
    let unified = |old_path: &str, new_path: &str, old: &str, new: &str| {
        maho_tools::unified_diff::create_unified_patch(old_path, new_path, old, new, 4)
    };
    // PERF-DIVERGENCE(senpi gpt-apply-patch/preview.ts): upstream runs diff_lines twice on the
    // same `(source.content, new_content)` pair (once for the unified patch and once for the
    // numbered preview diff); this port computes `diff_lines` once and shares the rows across
    // both renderers whenever the unified patch and preview diff share the same input pair.
    let (patch, diff) = match hunk {
        ParsedPatch::Add { .. } => {
            let rows = maho_tools::edit_diff::diff_lines(&source.content, new_content);
            let patch = maho_tools::unified_diff::create_unified_patch_from_rows(
                if operation == ApplyPatchOperation::Add {
                    "/dev/null"
                } else {
                    path
                },
                path,
                &rows,
                4,
            );
            let diff = create_patch_diff_from_rows(&rows, &source.content, new_content);
            (patch, diff)
        }
        ParsedPatch::Delete { .. } => {
            if new_content.is_empty() {
                let rows = maho_tools::edit_diff::diff_lines(&source.content, "");
                let patch = maho_tools::unified_diff::create_unified_patch_from_rows(
                    path,
                    "/dev/null",
                    &rows,
                    4,
                );
                let diff = create_patch_diff_from_rows(&rows, &source.content, "");
                (patch, diff)
            } else {
                let patch = unified(path, "/dev/null", &source.content, "");
                let diff = create_patch_diff(&source.content, new_content);
                (patch, diff)
            }
        }
        ParsedPatch::Update { .. } => match move_path
            .as_deref()
            .filter(|destination| !destination.is_empty() && *destination != path)
        {
            Some(move_path) => {
                let source_patch = unified(&format!("a/{path}"), "/dev/null", &source.content, "");
                let destination_patch = if let Some(destination) =
                    destination.filter(|destination| destination.exists)
                {
                    if destination.content == new_content {
                        String::new()
                    } else {
                        unified(
                            &format!("a/{move_path}"),
                            &format!("b/{move_path}"),
                            &destination.content,
                            new_content,
                        )
                    }
                } else {
                    unified("/dev/null", &format!("b/{move_path}"), "", new_content)
                };
                let patch = format!("{source_patch}{destination_patch}");
                let diff = create_patch_diff(&source.content, new_content);
                (patch, diff)
            }
            None => {
                let rows = maho_tools::edit_diff::diff_lines(&source.content, new_content);
                let patch = maho_tools::unified_diff::create_unified_patch_from_rows(
                    path,
                    move_path.as_deref().unwrap_or(path),
                    &rows,
                    4,
                );
                let diff = create_patch_diff_from_rows(&rows, &source.content, new_content);
                (patch, diff)
            }
        },
    };
    ApplyPatchPreviewFile {
        file_path: path.clone(),
        move_path,
        operation,
        binary: None,
        diff: diff.diff,
        patch: Some(patch),
        added: diff.added,
        removed: diff.removed,
    }
}
pub async fn create_patch_preview(cwd: &Path, hunks: &[ParsedPatch]) -> ApplyPatchPreview {
    let mut preview = ApplyPatchPreview::default();
    for hunk in hunks {
        let file = async {
            let path = match hunk {
                ParsedPatch::Add { file_path, .. }
                | ParsedPatch::Delete { file_path }
                | ParsedPatch::Update { file_path, .. } => file_path,
            };
            let source_path = resolve_patch_path(cwd, Path::new(path));
            let source = read_patch_file_snapshot(&source_path)
                .await
                .map_err(|error| error.to_string())?;
            let destination = match hunk {
                ParsedPatch::Update {
                    move_path: Some(destination),
                    ..
                } if !destination.is_empty() => read_move_destination(
                    &source_path,
                    &resolve_patch_path(cwd, Path::new(destination)),
                )
                .await
                .map_err(|error| error.to_string())?,
                _ => None,
            };
            let content = match hunk {
                ParsedPatch::Add { content, .. } => content.clone(),
                ParsedPatch::Delete { .. } => String::new(),
                ParsedPatch::Update { chunks, .. } => {
                    if source.binary
                        || destination
                            .as_ref()
                            .is_some_and(|destination| destination.binary)
                    {
                        String::new()
                    } else if chunks.is_empty() {
                        source.content.clone()
                    } else {
                        let content = replace_chunks(&source.content, path, chunks)?.0;
                        source.encode(&content, path)?;
                        content
                    }
                }
            };
            Ok::<_, String>(build_patch_preview_file(
                hunk,
                &source,
                &content,
                destination.as_ref(),
            ))
        }
        .await;
        if let Ok(file) = file {
            preview.added += file.added;
            preview.removed += file.removed;
            preview.files.push(file);
        }
    }
    preview
}
pub async fn create_pending_patch_update(
    cwd: &Path,
    patch_text: &str,
    progress: Option<crate::types::ApplyPatchProgress>,
    preview_override: Option<ApplyPatchPreview>,
) -> (String, Option<crate::types::ApplyPatchToolDetails>) {
    let title = progress.as_ref().map_or_else(
        || "Applying patch...".into(),
        |progress| {
            format!(
                "Applying patch ({}/{})...",
                progress.applied + progress.failed,
                progress.total
            )
        },
    );
    // The process directory can be deleted or unreadable under a long session; fall back to the tool cwd.
    let process_cwd = std::env::current_dir().unwrap_or_else(|_| cwd.to_path_buf());
    let with_preview = |preview: ApplyPatchPreview| {
        let text = format!(
            "{title}\n{}",
            crate::preview_format::format_patch_preview(
                &preview,
                &process_cwd.to_string_lossy(),
                true
            )
        );
        (
            text,
            Some(crate::types::ApplyPatchToolDetails {
                preview: Some(preview),
                progress: progress.clone(),
                result: None,
            }),
        )
    };
    if let Some(preview) = preview_override {
        return with_preview(preview);
    }
    if let Ok(hunks) = crate::parser::parse_patch(patch_text) {
        if hunks.is_empty() {
            return (
                title,
                progress.map(|progress| crate::types::ApplyPatchToolDetails {
                    progress: Some(progress),
                    ..Default::default()
                }),
            );
        }
        let preview = create_patch_preview(cwd, &hunks).await;
        if preview.files.iter().any(|file| {
            file.binary == Some(true)
                || file.operation != ApplyPatchOperation::Update
                || file.move_path.is_some()
                || !file.diff.trim().is_empty()
        }) {
            return with_preview(preview);
        }
    }
    let text = if progress.is_some() {
        title
    } else {
        let paths = crate::text::extract_patched_paths(patch_text);
        if paths.is_empty() {
            title
        } else {
            format!(
                "{title}\n{}",
                paths
                    .iter()
                    .map(|path| format!("• {path}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            )
        }
    };
    (
        text,
        progress.map(|progress| crate::types::ApplyPatchToolDetails {
            progress: Some(progress),
            ..Default::default()
        }),
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn preview_override_is_retained_without_filesystem_reads() {
        let preview = ApplyPatchPreview::default();
        let (_, details) = create_pending_patch_update(
            Path::new("/nonexistent"),
            "invalid",
            Some(crate::types::ApplyPatchProgress {
                applied: 1,
                failed: 1,
                total: 3,
            }),
            Some(preview.clone()),
        )
        .await;
        let details = details.unwrap();
        assert_eq!(details.preview, Some(preview));
        assert_eq!(details.progress.unwrap().failed, 1);
    }
    #[tokio::test]
    async fn malformed_patch_retains_progress_without_preview() {
        let (_, details) = create_pending_patch_update(
            Path::new("/nonexistent"),
            "invalid",
            Some(crate::types::ApplyPatchProgress {
                applied: 0,
                failed: 0,
                total: 1,
            }),
            None,
        )
        .await;
        let details = details.unwrap();
        assert!(details.preview.is_none());
        assert_eq!(details.progress.unwrap().total, 1);
    }
    #[test]
    fn add_over_existing_file_is_update() {
        let file = build_patch_preview_file(
            &ParsedPatch::Add {
                file_path: "a".into(),
                content: "new\n".into(),
            },
            &PatchFileSnapshot {
                exists: true,
                content: "old\n".into(),
                ..Default::default()
            },
            "new\n",
            None,
        );
        assert_eq!(file.operation, ApplyPatchOperation::Update);
        assert_eq!((file.added, file.removed), (1, 1));
    }
    #[test]
    fn binary_preview_has_no_text_patch() {
        let file = build_patch_preview_file(
            &ParsedPatch::Delete {
                file_path: "a".into(),
            },
            &PatchFileSnapshot {
                exists: true,
                binary: true,
                ..Default::default()
            },
            "",
            None,
        );
        assert_eq!(file.binary, Some(true));
        assert_eq!(file.patch, None);
    }
    #[test]
    fn move_to_matching_destination_omits_destination_patch() {
        let source = PatchFileSnapshot {
            exists: true,
            content: "same\n".into(),
            ..Default::default()
        };
        let file = build_patch_preview_file(
            &ParsedPatch::Update {
                file_path: "a".into(),
                move_path: Some("b".into()),
                chunks: vec![],
            },
            &source,
            "same\n",
            Some(&source),
        );
        let patch = file.patch.unwrap();
        assert!(patch.contains("--- a/a\n+++ /dev/null"));
        assert!(!patch.contains("b/b"));
    }

    #[test]
    fn single_diff_preview_matches_two_pass_for_add_delete_update() {
        let cases = [
            (
                ParsedPatch::Add {
                    file_path: "new.rs".into(),
                    content: "line 1\nline 2\n".into(),
                },
                PatchFileSnapshot::default(),
                "line 1\nline 2\n",
                "/dev/null",
                "new.rs",
            ),
            (
                ParsedPatch::Delete {
                    file_path: "old.rs".into(),
                },
                PatchFileSnapshot {
                    exists: true,
                    content: "a\r\nb\r\n".into(),
                    ..Default::default()
                },
                "",
                "old.rs",
                "/dev/null",
            ),
            (
                ParsedPatch::Update {
                    file_path: "mod.rs".into(),
                    move_path: None,
                    chunks: vec![],
                },
                PatchFileSnapshot {
                    exists: true,
                    content: "a\nb\nc\n".into(),
                    ..Default::default()
                },
                "a\nB\nc\n",
                "mod.rs",
                "mod.rs",
            ),
            (
                ParsedPatch::Update {
                    file_path: "same.rs".into(),
                    move_path: None,
                    chunks: vec![],
                },
                PatchFileSnapshot {
                    exists: true,
                    content: "a\nb".into(),
                    ..Default::default()
                },
                "a\nb",
                "same.rs",
                "same.rs",
            ),
        ];
        for (hunk, source, new_content, old_hdr, new_hdr) in cases {
            let preview = build_patch_preview_file(&hunk, &source, new_content, None);
            let expected_patch = maho_tools::unified_diff::create_unified_patch(
                old_hdr,
                new_hdr,
                &source.content,
                new_content,
                4,
            );
            let expected_diff = create_patch_diff(&source.content, new_content);
            assert_eq!(preview.patch.as_deref(), Some(expected_patch.as_str()));
            assert_eq!(preview.diff, expected_diff.diff);
            assert_eq!(preview.added, expected_diff.added);
            assert_eq!(preview.removed, expected_diff.removed);
        }
    }

    #[test]
    #[ignore = "10WH release microbenchmark"]
    fn bench_10wh_apply_patch_preview_after() {
        use std::hint::black_box;
        use std::time::Instant;

        let lines_20k: String = (0..20_000)
            .map(|i| format!("let value_{i:05} = {i};\n"))
            .collect();
        let add_hunk = ParsedPatch::Add {
            file_path: "big.rs".into(),
            content: lines_20k.clone(),
        };
        let empty = PatchFileSnapshot::default();
        let iters = 10;
        let t0 = Instant::now();
        for _ in 0..iters {
            black_box(build_patch_preview_file(
                &add_hunk, &empty, &lines_20k, None,
            ));
        }
        let after_add_20k = t0.elapsed() / iters;

        let prefix: String = (0..10_000)
            .map(|i| format!("let value_{i:05} = {i};\n"))
            .collect();
        let middle: String = (0..2_000)
            .map(|i| format!("let inserted_{i:04} = {i};\n"))
            .collect();
        let suffix: String = (10_000..20_000)
            .map(|i| format!("let value_{i:05} = {i};\n"))
            .collect();
        let with_insert = format!("{prefix}{middle}{suffix}");
        let update_hunk = ParsedPatch::Update {
            file_path: "big.rs".into(),
            move_path: None,
            chunks: vec![],
        };
        let existing = PatchFileSnapshot {
            exists: true,
            content: lines_20k,
            ..Default::default()
        };
        let t1 = Instant::now();
        for _ in 0..iters {
            black_box(build_patch_preview_file(
                &update_hunk,
                &existing,
                &with_insert,
                None,
            ));
        }
        let after_update_2k_in_20k = t1.elapsed() / iters;
        println!("=== 10WH maho-apply-patch preview AFTER (--release) ===");
        println!("preview_add_20k:            after={after_add_20k:?}");
        println!("preview_insert_2k_in_20k:   after={after_update_2k_in_20k:?}");
    }
}
