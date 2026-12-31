use crate::{
    parser::parse_patch,
    text::normalize_patch_text,
    types::{ApplyPatchResult, ParsedPatch},
};
fn js_whitespace(character: char) -> bool {
    matches!(character,'\u{0009}'..='\u{000d}'|'\u{0020}'|'\u{00a0}'|'\u{1680}'|'\u{2000}'..='\u{200a}'|'\u{2028}'|'\u{2029}'|'\u{202f}'|'\u{205f}'|'\u{3000}'|'\u{feff}')
}
pub fn parse_non_empty_patch(patch_text: &str) -> Result<Vec<ParsedPatch>, String> {
    let hunks = parse_patch(patch_text)?;
    if hunks.is_empty() {
        return Err(
            if normalize_patch_text(patch_text).trim_matches(js_whitespace)
                == "*** Begin Patch\n*** End Patch"
            {
                "patch rejected: empty patch"
            } else {
                "apply_patch verification failed: no hunks found"
            }
            .into(),
        );
    }
    Ok(hunks)
}
pub fn compact_apply_patch_result(mut result: ApplyPatchResult) -> ApplyPatchResult {
    for operation in &mut result.details.applied_operations {
        operation.preview.diff.clear();
        operation.preview.patch = None;
    }
    result
}
use crate::{
    errors::ApplyPatchError,
    patch_replace::replace_chunks,
    preview::{build_patch_preview_file, read_move_destination, read_patch_file_snapshot},
    recovery::create_recovery_instructions,
    types::{AppliedPatchOperation, ApplyPatchFailure},
    workspace::resolve_patch_path,
};
use maho_machine_ops::{AbortSignal, FILESYSTEM_ANSWER_DEADLINE_MS, MachineOpError};
use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};
#[derive(Debug)]
struct MutationError {
    message: String,
    code: Option<String>,
}
impl From<String> for MutationError {
    fn from(message: String) -> Self {
        Self {
            message,
            code: None,
        }
    }
}
impl From<std::io::Error> for MutationError {
    fn from(error: std::io::Error) -> Self {
        Self {
            message: error.to_string(),
            code: match error.kind() {
                std::io::ErrorKind::NotFound => Some("ENOENT".into()),
                std::io::ErrorKind::PermissionDenied => Some(
                    if error.raw_os_error() == Some(1) {
                        "EPERM"
                    } else {
                        "EACCES"
                    }
                    .into(),
                ),
                std::io::ErrorKind::AlreadyExists => Some("EEXIST".into()),
                std::io::ErrorKind::NotADirectory => Some("ENOTDIR".into()),
                std::io::ErrorKind::IsADirectory => Some("EISDIR".into()),
                _ => None,
            },
        }
    }
}
impl From<MachineOpError> for MutationError {
    fn from(error: MachineOpError) -> Self {
        Self {
            message: error.message,
            code: error.fs_code,
        }
    }
}
static TEMP_ID: AtomicU64 = AtomicU64::new(0);
/// An unused name beside `path`.
fn temporary_path(path: &Path) -> PathBuf {
    PathBuf::from(format!(
        "{}.tmp.{}.{}",
        path.display(),
        std::process::id(),
        TEMP_ID.fetch_add(1, Ordering::Relaxed)
    ))
}
struct FileOperations {
    permissions: Option<std::fs::Permissions>,
}
pub(crate) fn machine_op_to_io(err: maho_machine_ops::MachineOpError) -> std::io::Error {
    let kind = match err.code {
        maho_machine_ops::OpErrorCode::NotFound => std::io::ErrorKind::NotFound,
        maho_machine_ops::OpErrorCode::PermissionDenied
        | maho_machine_ops::OpErrorCode::PolicyDenied => std::io::ErrorKind::PermissionDenied,
        _ => match err.fs_code.as_deref() {
            Some("EEXIST") => std::io::ErrorKind::AlreadyExists,
            Some("ENOTDIR") => std::io::ErrorKind::NotADirectory,
            Some("EISDIR") => std::io::ErrorKind::IsADirectory,
            _ => std::io::ErrorKind::Other,
        },
    };
    std::io::Error::new(kind, err.message)
}
impl crate::types::AtomicWriteOperations for FileOperations {
    fn write_file<'a>(
        &'a self,
        path: &'a Path,
        content: &'a [u8],
    ) -> crate::types::AtomicWriteFuture<'a> {
        Box::pin(async move {
            use tokio::io::AsyncWriteExt;
            let options = maho_machine_ops::ToolOpenOptions {
                write: true,
                create_new: true,
                #[cfg(unix)]
                mode: if self.permissions.is_some() {
                    0o600
                } else {
                    0o666
                },
                ..Default::default()
            };
            let mut file = maho_machine_ops::open_tool_file(path, options, None)
                .await
                .map_err(machine_op_to_io)?;
            file.write_all(content).await?;
            file.flush().await?;
            if let Some(permissions) = &self.permissions {
                file.set_permissions(permissions.clone()).await?;
            }
            Ok(())
        })
    }
    fn rename<'a>(&'a self, from: &'a Path, to: &'a Path) -> crate::types::AtomicWriteFuture<'a> {
        Box::pin(async move {
            maho_machine_ops::rename_tool_file(from, to)
                .await
                .map_err(machine_op_to_io)
        })
    }
    fn unlink<'a>(&'a self, path: &'a Path) -> crate::types::AtomicWriteFuture<'a> {
        Box::pin(async move {
            maho_machine_ops::remove_tool_file(path)
                .await
                .map_err(machine_op_to_io)
        })
    }
}
/// Writes an existing file in place, like write and edit.
///
/// SAFETY-DIVERGENCE(senpi gpt-apply-patch/apply.ts): upstream renames a new file over it, which replaces a symlink,
/// splits hard links and loses the owner, access rules and extended attributes.
async fn write_existing_file(path: &Path, content: &[u8]) -> Result<(), MutationError> {
    maho_machine_ops::write_whole(
        path,
        content,
        &AbortSignal::default(),
        FILESYSTEM_ANSWER_DEADLINE_MS,
    )
    .await
    .map_err(MutationError::from)
}
/// Creates the file at `path` with the permissions of `moved_from`, the file it takes over from.
async fn create_file(
    path: &Path,
    content: &[u8],
    moved_from: Option<&Path>,
) -> Result<(), MutationError> {
    let permissions = match moved_from {
        Some(source) => Some(tokio::fs::metadata(source).await?.permissions()),
        None => None,
    };
    maho_machine_ops::create_tool_dir_all_ms(
        path.parent().expect("resolved parent"),
        None,
        FILESYSTEM_ANSWER_DEADLINE_MS,
    )
    .await?;
    write_file_atomic_with_operations(path, content, &FileOperations { permissions })
        .await
        .map_err(MutationError::from)
}
/// Leaves the one file both paths name at `destination` only. They are two links to it, or two spellings of one name,
/// where unlinking the source would delete the file: moving the source aside first shows which.
///
/// SAFETY-DIVERGENCE(senpi gpt-apply-patch/apply.ts): upstream compares the paths only and unlinks the source.
async fn rename_same_file(source: &Path, destination: &Path) -> Result<(), MutationError> {
    let aside = temporary_path(source);
    maho_machine_ops::rename_tool_file(source, &aside).await?;
    let moved = match tokio::fs::metadata(destination).await {
        Ok(_) => maho_machine_ops::remove_tool_file(&aside).await,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            maho_machine_ops::rename_tool_file(&aside, destination).await
        }
        Err(error) => Err(maho_machine_ops::MachineOpError::from_io(
            &error,
            Some("stat"),
            Some(destination),
        )),
    };
    moved
        .map_err(MutationError::from)
        .map_err(|error| match std::fs::rename(&aside, source) {
            Ok(()) => error,
            Err(restore) => MutationError::from(format!(
                "{}; the file is now at {}: {restore}",
                error.message,
                aside.display()
            )),
        })
}
pub async fn write_file_atomic_with_operations(
    path: &Path,
    content: &[u8],
    operations: &dyn crate::types::AtomicWriteOperations,
) -> std::io::Result<()> {
    let temp = temporary_path(path);
    operations.write_file(&temp, content).await?;
    match operations.rename(&temp, path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            operations.unlink(path).await?;
            operations.rename(&temp, path).await?;
            Ok(())
        }
        Err(error) => Err(error),
    }
}
async fn apply_single_hunk(
    cwd: &Path,
    hunk: &ParsedPatch,
) -> Result<(String, String, usize, crate::types::ApplyPatchPreviewFile), MutationError> {
    let file = match hunk {
        ParsedPatch::Add { file_path, .. }
        | ParsedPatch::Delete { file_path }
        | ParsedPatch::Update { file_path, .. } => file_path,
    };
    let path = resolve_patch_path(cwd, Path::new(file));
    let move_path = if let ParsedPatch::Update {
        move_path: Some(destination),
        ..
    } = hunk
    {
        if destination.is_empty() {
            None
        } else {
            Some(resolve_patch_path(cwd, Path::new(destination)))
        }
    } else {
        None
    };
    let paths: Vec<PathBuf> = std::iter::once(&path).chain(&move_path).cloned().collect();
    let _locks = maho_machine_ops::lock_file_mutations(&paths).await?;
    let source = read_patch_file_snapshot(&path).await?;
    match hunk {
        ParsedPatch::Add { content, .. } => {
            let preview = build_patch_preview_file(hunk, &source, content, None);
            if source.exists {
                write_existing_file(&path, content.as_bytes()).await?;
            } else {
                create_file(&path, content.as_bytes(), None).await?;
            }
            Ok((format!("add: {file}"), file.clone(), 0, preview))
        }
        ParsedPatch::Delete { .. } => {
            let preview = build_patch_preview_file(hunk, &source, "", None);
            maho_machine_ops::remove_tool_file(&path).await?;
            Ok((format!("delete: {file}"), file.clone(), 0, preview))
        }
        ParsedPatch::Update {
            chunks,
            move_path: destination,
            ..
        } => {
            if !source.exists {
                return Err(MutationError {
                    message: format!(
                        "ENOENT: no such file or directory, open '{}'",
                        path.display()
                    ),
                    code: Some("ENOENT".into()),
                });
            }
            let move_destination = match &move_path {
                Some(destination) => read_move_destination(&path, destination).await?,
                None => None,
            };
            if source.binary {
                if !chunks.is_empty() {
                    return Err(format!(
                        "apply_patch cannot apply text hunks to binary file: {file}"
                    )
                    .into());
                }
                if move_path.is_none() {
                    return Err(format!(
                        "apply_patch cannot update binary file without a move destination: {file}"
                    )
                    .into());
                }
            }
            let (content, fuzz) = if chunks.is_empty() {
                (source.content.clone(), 0)
            } else {
                replace_chunks(&source.content, file, chunks)?
            };
            let fuzz = fuzz as usize;
            let encoded;
            let bytes = match &source.bytes {
                Some(bytes) => bytes,
                None => {
                    encoded = source.encode(&content, file)?;
                    &encoded
                }
            };
            let preview =
                build_patch_preview_file(hunk, &source, &content, move_destination.as_ref());
            let Some(destination_path) = &move_path else {
                write_existing_file(&path, bytes).await?;
                return Ok((format!("update: {file}"), file.clone(), fuzz, preview));
            };
            match &move_destination {
                None => {
                    // A move without hunks changes the name only.
                    if !chunks.is_empty() {
                        write_existing_file(&path, bytes).await?;
                    }
                    if destination_path != &path {
                        rename_same_file(&path, destination_path).await?;
                    }
                }
                Some(existing) => {
                    if existing.exists {
                        write_existing_file(destination_path, bytes).await?;
                    } else {
                        create_file(destination_path, bytes, Some(&path)).await?;
                    }
                    maho_machine_ops::remove_tool_file(&path).await?;
                }
            }
            let destination = destination.as_ref().expect("move destination");
            Ok((
                format!("move: {file} -> {destination}"),
                destination.clone(),
                fuzz,
                preview,
            ))
        }
    }
}
pub type ApplyPatchProgressCallback<'a> = dyn Fn(
        crate::types::ApplyPatchProgress,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>>
    + Send
    + Sync
    + 'a;
pub async fn apply_patch_detailed(
    cwd: &Path,
    patch_text: &str,
) -> Result<ApplyPatchResult, String> {
    apply_patch_detailed_with_progress(cwd, patch_text, None).await
}
pub async fn apply_patch_detailed_with_progress(
    cwd: &Path,
    patch_text: &str,
    on_progress: Option<&ApplyPatchProgressCallback<'_>>,
) -> Result<ApplyPatchResult, String> {
    apply_hunks(cwd, parse_non_empty_patch(patch_text)?, false, on_progress)
        .await
        .map_err(|error| error.to_string())
}
pub async fn apply_patch(cwd: &Path, patch_text: &str) -> Result<Vec<String>, ApplyPatchError> {
    let hunks = parse_non_empty_patch(patch_text)
        .map_err(|message| ApplyPatchError::new(message, ApplyPatchResult::default()))?;
    Ok(apply_hunks(cwd, hunks, true, None).await?.summaries)
}
async fn apply_hunks(
    cwd: &Path,
    hunks: Vec<ParsedPatch>,
    fail_fast: bool,
    on_progress: Option<&ApplyPatchProgressCallback<'_>>,
) -> Result<ApplyPatchResult, ApplyPatchError> {
    let total = hunks.len();
    let mut result = ApplyPatchResult::default();
    for (operation_index, hunk) in hunks.into_iter().enumerate() {
        match apply_single_hunk(cwd, &hunk).await {
            Ok((summary, file, fuzz, preview)) => {
                result.summaries.push(summary);
                result.applied_files.push(file);
                result.details.fuzz += fuzz;
                result
                    .details
                    .applied_operations
                    .push(AppliedPatchOperation {
                        operation_index,
                        preview,
                    });
            }
            Err(error) => {
                let (file_path, operation) = match hunk {
                    ParsedPatch::Add { file_path, .. } => {
                        (file_path, crate::types::ApplyPatchOperation::Add)
                    }
                    ParsedPatch::Delete { file_path } => {
                        (file_path, crate::types::ApplyPatchOperation::Delete)
                    }
                    ParsedPatch::Update { file_path, .. } => {
                        (file_path, crate::types::ApplyPatchOperation::Update)
                    }
                };
                result.failures.push(ApplyPatchFailure {
                    operation_index,
                    file_path,
                    operation,
                    message: error.message.clone(),
                    code: error.code,
                });
                if fail_fast {
                    result.has_partial_success = !result.applied_files.is_empty();
                    result.recovery_instructions =
                        create_recovery_instructions(&result.applied_files, &result.failures);
                    result.details.fuzz = 0;
                    return Err(ApplyPatchError::new(
                        error.message,
                        compact_apply_patch_result(result),
                    ));
                }
            }
        }
        if let Some(on_progress) = on_progress {
            let _ = on_progress(crate::types::ApplyPatchProgress {
                applied: result.applied_files.len(),
                failed: result.failures.len(),
                total,
            })
            .await;
        }
    }
    result.has_partial_success = !result.applied_files.is_empty() && !result.failures.is_empty();
    result.recovery_instructions =
        create_recovery_instructions(&result.applied_files, &result.failures);
    Ok(result)
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{AppliedPatchOperation, ApplyPatchOperation, ApplyPatchPreviewFile};
    #[cfg(unix)]
    #[tokio::test]
    async fn identity_file_and_its_hard_link_are_refused_before_any_change() {
        const IDENTITY: &str = "{\"kind\":\"device\",\"v\":1}\n";
        let directory = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(directory.path()).unwrap();
        let service = root.join("svc");
        std::fs::create_dir(&service).unwrap();
        let identity = service.join("device-identity.json");
        std::fs::write(&identity, IDENTITY).unwrap();
        std::fs::hard_link(&identity, root.join("alias.txt")).unwrap();
        for patch in [
            "*** Begin Patch\n*** Delete File: alias.txt\n*** End Patch",
            "*** Begin Patch\n*** Update File: alias.txt\n@@\n-{\"kind\":\"device\",\"v\":1}\n+x\n*** End Patch",
        ] {
            let error = maho_machine_ops::with_device_identity_directory(
                Some(service.clone()),
                apply_patch(&root, patch),
            )
            .await
            .expect_err("a protected identity is refused");
            assert!(
                error.to_string().contains("IDENTITY_FILE_REFUSED"),
                "{error}"
            );
            assert_eq!(std::fs::read_to_string(&identity).unwrap(), IDENTITY);
            assert!(root.join("alias.txt").exists());
        }
    }
    #[tokio::test]
    async fn add_file_uses_atomic_write_for_nested_and_absolute_paths() {
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let summaries = apply_patch(
            workspace.path(),
            "*** Begin Patch\n*** Add File: nested/new.txt\n+hello\n*** End Patch",
        )
        .await
        .unwrap();
        assert_eq!(summaries, ["add: nested/new.txt"]);
        assert_eq!(
            tokio::fs::read(workspace.path().join("nested/new.txt"))
                .await
                .unwrap(),
            b"hello\n"
        );
        let path = outside.path().join("outside.txt");
        let patch = format!(
            "*** Begin Patch\n*** Add File: {}\n+outside\n*** End Patch",
            path.display()
        );
        apply_patch(workspace.path(), &patch).await.unwrap();
        assert_eq!(tokio::fs::read(&path).await.unwrap(), b"outside\n");
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 1);
    }
    #[tokio::test]
    async fn atomic_rename_retries_eexist_after_unlink() {
        struct Operations {
            renames: AtomicU64,
            unlinks: AtomicU64,
        }
        impl crate::types::AtomicWriteOperations for Operations {
            fn write_file<'a>(
                &'a self,
                path: &'a Path,
                content: &'a [u8],
            ) -> crate::types::AtomicWriteFuture<'a> {
                static FILES: FileOperations = FileOperations { permissions: None };
                FILES.write_file(path, content)
            }
            fn rename<'a>(
                &'a self,
                from: &'a Path,
                to: &'a Path,
            ) -> crate::types::AtomicWriteFuture<'a> {
                Box::pin(async move {
                    if self.renames.fetch_add(1, Ordering::Relaxed) == 0 {
                        return Err(std::io::ErrorKind::AlreadyExists.into());
                    }
                    tokio::fs::rename(from, to).await
                })
            }
            fn unlink<'a>(&'a self, path: &'a Path) -> crate::types::AtomicWriteFuture<'a> {
                self.unlinks.fetch_add(1, Ordering::Relaxed);
                Box::pin(tokio::fs::remove_file(path))
            }
        }
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("atomic.txt");
        tokio::fs::write(&path, b"old\n").await.unwrap();
        let operations = Operations {
            renames: AtomicU64::new(0),
            unlinks: AtomicU64::new(0),
        };
        write_file_atomic_with_operations(&path, b"new\n", &operations)
            .await
            .unwrap();
        assert_eq!(tokio::fs::read(&path).await.unwrap(), b"new\n");
        assert_eq!(operations.renames.load(Ordering::Relaxed), 2);
        assert_eq!(operations.unlinks.load(Ordering::Relaxed), 1);
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }
    #[tokio::test]
    async fn detailed_result_tracks_fuzz_tier() {
        let directory = tempfile::tempdir().unwrap();
        tokio::fs::write(directory.path().join("fuzz.txt"), "value   \n")
            .await
            .unwrap();
        let result = apply_patch_detailed(
            directory.path(),
            "*** Begin Patch\n*** Update File: fuzz.txt\n@@\n-value\n+value!\n*** End Patch",
        )
        .await
        .unwrap();
        assert!(result.failures.is_empty());
        assert!(result.details.fuzz > 0);
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn directory_symlink_can_target_outside_workspace() {
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), workspace.path().join("link")).unwrap();
        apply_patch(
            workspace.path(),
            "*** Begin Patch\n*** Add File: link/outside.txt\n+outside\n*** End Patch",
        )
        .await
        .unwrap();
        assert_eq!(
            tokio::fs::read_to_string(outside.path().join("outside.txt"))
                .await
                .unwrap(),
            "outside\n"
        );
    }
    #[tokio::test]
    async fn directory_failure_is_not_a_context_reread_candidate() {
        let directory = tempfile::tempdir().unwrap();
        tokio::fs::create_dir(directory.path().join("folder"))
            .await
            .unwrap();
        let result = apply_patch_detailed(
            directory.path(),
            "*** Begin Patch\n*** Delete File: folder\n*** End Patch",
        )
        .await
        .unwrap();
        assert_eq!(
            result.failures[0].code.as_deref(),
            Some(if cfg!(windows) { "EACCES" } else { "EISDIR" })
        );
        assert!(result.recovery_instructions.must_read_files.is_empty());
    }
    #[tokio::test]
    async fn missing_update_uses_node_enoent_message_shape() {
        let directory = tempfile::tempdir().unwrap();
        let result = apply_patch_detailed(
            directory.path(),
            "*** Begin Patch\n*** Update File: missing\n@@\n-old\n+new\n*** End Patch",
        )
        .await
        .unwrap();
        assert_eq!(result.failures[0].code.as_deref(), Some("ENOENT"));
        assert!(
            result.failures[0]
                .message
                .starts_with("ENOENT: no such file or directory, open '")
        );
    }
    #[tokio::test]
    async fn progress_errors_do_not_interrupt_mutations() {
        let directory = tempfile::tempdir().unwrap();
        tokio::fs::write(directory.path().join("first.txt"), "one\n")
            .await
            .unwrap();
        tokio::fs::write(directory.path().join("second.txt"), "two\n")
            .await
            .unwrap();
        let callback = |_| {
            Box::pin(async { Err("render failed".into()) })
                as std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>>
        };
        let result=apply_patch_detailed_with_progress(directory.path(),"*** Begin Patch\n*** Update File: first.txt\n@@\n-one\n+ONE\n*** Update File: second.txt\n@@\n-two\n+TWO\n*** End Patch",Some(&callback)).await.unwrap();
        assert!(result.failures.is_empty());
        assert_eq!(result.applied_files, ["first.txt", "second.txt"]);
        assert_eq!(
            tokio::fs::read_to_string(directory.path().join("first.txt"))
                .await
                .unwrap(),
            "ONE\n"
        );
        assert_eq!(
            tokio::fs::read_to_string(directory.path().join("second.txt"))
                .await
                .unwrap(),
            "TWO\n"
        );
    }
    #[tokio::test]
    async fn concurrent_patches_to_same_file_preserve_both_updates() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("shared.txt");
        tokio::fs::write(&path, "first\nsecond\n").await.unwrap();
        let first = apply_patch_detailed(
            directory.path(),
            "*** Begin Patch\n*** Update File: shared.txt\n@@\n-first\n+FIRST\n*** End Patch",
        );
        let second = apply_patch_detailed(
            directory.path(),
            "*** Begin Patch\n*** Update File: shared.txt\n@@\n-second\n+SECOND\n*** End Patch",
        );
        let (first, second) = tokio::join!(first, second);
        assert!(first.unwrap().failures.is_empty());
        assert!(second.unwrap().failures.is_empty());
        assert_eq!(
            tokio::fs::read_to_string(path).await.unwrap(),
            "FIRST\nSECOND\n"
        );
    }
    #[tokio::test]
    async fn detailed_application_continues_after_failure() {
        let directory = tempfile::tempdir().unwrap();
        let patch = "*** Begin Patch\n*** Add File: first\n+one\n*** Update File: missing\n@@\n-old\n+new\n*** Add File: last\n+three\n*** End Patch";
        let result = apply_patch_detailed(directory.path(), patch).await.unwrap();
        assert_eq!(result.applied_files, ["first", "last"]);
        assert_eq!(result.failures.len(), 1);
        assert_eq!(result.failures[0].code.as_deref(), Some("ENOENT"));
        assert!(result.has_partial_success);
        assert_eq!(
            tokio::fs::read_to_string(directory.path().join("last"))
                .await
                .unwrap(),
            "three\n"
        );
    }
    #[tokio::test]
    async fn fail_fast_keeps_earlier_success_and_does_not_apply_later_files() {
        let directory = tempfile::tempdir().unwrap();
        let patch = "*** Begin Patch\n*** Add File: first\n+one\n*** Delete File: missing\n*** Add File: last\n+three\n*** End Patch";
        let error = apply_patch(directory.path(), patch).await.unwrap_err();
        assert_eq!(error.result.applied_files, ["first"]);
        assert!(error.has_partial_success());
        assert!(!directory.path().join("last").exists());
        assert_eq!(error.result.details.applied_operations[0].preview.diff, "");
    }
    #[tokio::test]
    async fn text_move_and_delete_use_real_filesystem() {
        let directory = tempfile::tempdir().unwrap();
        apply_patch(
            directory.path(),
            "*** Begin Patch\n*** Add File: a\n+old\n*** End Patch",
        )
        .await
        .unwrap();
        apply_patch(directory.path(),"*** Begin Patch\n*** Update File: a\n*** Move to: nested/b\n@@\n-old\n+new\n*** End Patch").await.unwrap();
        assert!(!directory.path().join("a").exists());
        assert_eq!(
            tokio::fs::read_to_string(directory.path().join("nested/b"))
                .await
                .unwrap(),
            "new\n"
        );
        apply_patch(
            directory.path(),
            "*** Begin Patch\n*** Delete File: nested/b\n*** End Patch",
        )
        .await
        .unwrap();
        assert!(!directory.path().join("nested/b").exists());
    }
    async fn apply_one(directory: &Path, body: &str) -> ApplyPatchResult {
        let patch = format!("*** Begin Patch\n{body}\n*** End Patch");
        // Two waits for one lock never end, so the wait is bounded.
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            apply_patch_detailed(directory, &patch),
        )
        .await
        .expect("the patch does not wait for its own lock")
        .unwrap();
        assert!(result.failures.is_empty(), "{:?}", result.failures);
        result
    }
    fn names(directory: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }
    const MOVE_A: &str = "*** Update File: a\n*** Move to: b\n@@\n-old\n+new";
    #[cfg(unix)]
    #[tokio::test]
    async fn move_through_a_linked_directory_keeps_the_file() {
        let directory = tempfile::tempdir().unwrap();
        let real = directory.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, directory.path().join("link")).unwrap();
        std::fs::write(real.join("a"), "old\n").unwrap();
        apply_one(
            directory.path(),
            "*** Update File: real/a\n*** Move to: link/a\n@@\n-old\n+new",
        )
        .await;
        assert_eq!(names(&real), ["a"]);
        assert_eq!(std::fs::read(real.join("a")).unwrap(), b"new\n");
        apply_one(
            directory.path(),
            "*** Update File: real/a\n*** Move to: link/b",
        )
        .await;
        assert_eq!(names(&real), ["b"]);
        assert_eq!(std::fs::read(real.join("b")).unwrap(), b"new\n");
    }
    #[cfg(any(target_os = "macos", windows))]
    #[tokio::test]
    async fn case_only_move_renames_the_file() {
        for body in ["", "\n@@\n-old\n+new"] {
            let directory = tempfile::tempdir().unwrap();
            std::fs::write(directory.path().join("Readme.md"), "old\n").unwrap();
            let result = apply_one(
                directory.path(),
                &format!("*** Update File: Readme.md\n*** Move to: README.md{body}"),
            )
            .await;
            assert_eq!(result.applied_files, ["README.md"]);
            assert_eq!(names(directory.path()), ["README.md"]);
            assert_eq!(
                std::fs::read_to_string(directory.path().join("README.md")).unwrap(),
                if body.is_empty() { "old\n" } else { "new\n" }
            );
        }
    }
    #[tokio::test]
    async fn move_onto_a_hard_link_of_the_file_removes_the_source_name_only() {
        let directory = tempfile::tempdir().unwrap();
        for name in ["a", "b", "c"] {
            let path = directory.path().join(name);
            match name {
                "a" => std::fs::write(path, "old\n").unwrap(),
                _ => std::fs::hard_link(directory.path().join("a"), path).unwrap(),
            }
        }
        apply_one(directory.path(), MOVE_A).await;
        assert_eq!(names(directory.path()), ["b", "c"]);
        for name in ["b", "c"] {
            assert_eq!(
                std::fs::read(directory.path().join(name)).unwrap(),
                b"new\n"
            );
        }
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn move_between_a_symlink_and_its_target_keeps_the_text() {
        for (file, link) in [("a", "b"), ("b", "a")] {
            let directory = tempfile::tempdir().unwrap();
            std::fs::write(directory.path().join(file), "old\n").unwrap();
            std::os::unix::fs::symlink(file, directory.path().join(link)).unwrap();
            apply_one(directory.path(), MOVE_A).await;
            assert_eq!(names(directory.path()), ["b"]);
            let moved = directory.path().join("b");
            assert!(std::fs::symlink_metadata(&moved).unwrap().is_file());
            assert_eq!(std::fs::read(&moved).unwrap(), b"new\n");
        }
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn move_to_a_new_name_keeps_the_mode() {
        use std::os::unix::fs::PermissionsExt;
        for (content, hunk) in [(&b"old\n"[..], "\n@@\n-old\n+new"), (&b"\0\xff"[..], "")] {
            let directory = tempfile::tempdir().unwrap();
            let source = directory.path().join("a");
            std::fs::write(&source, content).unwrap();
            std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o755)).unwrap();
            apply_one(
                directory.path(),
                &format!("*** Update File: a\n*** Move to: b{hunk}"),
            )
            .await;
            let mode = std::fs::metadata(directory.path().join("b"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o755);
        }
    }
    #[tokio::test]
    async fn existing_files_are_written_in_place() {
        for body in [
            "*** Update File: a\n@@\n-old\n+new",
            "*** Add File: a\n+new",
            "*** Update File: source\n*** Move to: a\n@@\n-old\n+new",
        ] {
            let directory = tempfile::tempdir().unwrap();
            std::fs::write(directory.path().join("source"), "old\n").unwrap();
            std::fs::write(directory.path().join("a"), "old\n").unwrap();
            std::fs::hard_link(directory.path().join("a"), directory.path().join("linked"))
                .unwrap();
            apply_one(directory.path(), body).await;
            assert_eq!(
                std::fs::read(directory.path().join("linked")).unwrap(),
                b"new\n",
                "{body}"
            );
        }
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn update_through_a_symlink_keeps_the_symlink() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("real"), "old\n").unwrap();
        let link = directory.path().join("link");
        std::os::unix::fs::symlink("real", &link).unwrap();
        apply_one(directory.path(), "*** Update File: link\n@@\n-old\n+new").await;
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(
            std::fs::read(directory.path().join("real")).unwrap(),
            b"new\n"
        );
    }
    #[tokio::test]
    async fn binary_move_preserves_exact_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let bytes = [0, 255, 1, 2];
        tokio::fs::write(directory.path().join("a"), bytes)
            .await
            .unwrap();
        let result = apply_patch_detailed(
            directory.path(),
            "*** Begin Patch\n*** Update File: a\n*** Move to: b\n*** End Patch",
        )
        .await
        .unwrap();
        assert!(result.failures.is_empty());
        assert_eq!(
            tokio::fs::read(directory.path().join("b")).await.unwrap(),
            bytes
        );
        assert!(!directory.path().join("a").exists());
    }
    #[tokio::test]
    async fn upstream_context_failure_requires_reread_but_missing_file_does_not() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("exists.txt");
        tokio::fs::write(&path, b"line\n").await.unwrap();
        let result=apply_patch_detailed(directory.path(),"*** Begin Patch\n*** Update File: exists.txt\n@@\n-missing\n+new\n*** Update File: absent.txt\n@@\n-old\n+new\n*** End Patch").await.unwrap();
        assert_eq!(result.failures.len(), 2);
        assert_eq!(result.recovery_instructions.must_read_files, ["exists.txt"]);
        assert_eq!(
            result.recovery_instructions.failed_files,
            ["exists.txt", "absent.txt"]
        );
        assert_eq!(result.failures[1].code.as_deref(), Some("ENOENT"));
        assert_eq!(tokio::fs::read(&path).await.unwrap(), b"line\n");
        assert!(result.applied_files.is_empty());
    }
    #[test]
    fn empty_envelope_is_rejected_before_any_mutation() {
        assert_eq!(
            parse_non_empty_patch("*** Begin Patch\n*** End Patch").unwrap_err(),
            "patch rejected: empty patch"
        );
        assert_eq!(
            parse_non_empty_patch("*** Begin Patch\nnoise\n*** End Patch").unwrap_err(),
            "apply_patch verification failed: no hunks found"
        );
    }
    #[test]
    fn compact_result_preserves_recovery_metadata() {
        let mut result = ApplyPatchResult::default();
        result.applied_files.push("a".into());
        result
            .details
            .applied_operations
            .push(AppliedPatchOperation {
                operation_index: 1,
                preview: ApplyPatchPreviewFile {
                    file_path: "a".into(),
                    move_path: None,
                    operation: ApplyPatchOperation::Add,
                    binary: None,
                    diff: "large".into(),
                    patch: Some("large".into()),
                    added: 1,
                    removed: 0,
                },
            });
        let compact = compact_apply_patch_result(result);
        assert_eq!(compact.applied_files, ["a"]);
        assert_eq!(compact.details.applied_operations[0].operation_index, 1);
        assert!(
            compact.details.applied_operations[0]
                .preview
                .diff
                .is_empty()
        );
        assert_eq!(compact.details.applied_operations[0].preview.patch, None);
    }
}
