//! Port of `packages/coding-agent/src/core/tools/write.ts`.

pub use crate::write_core::{
    WriteBaseline, WriteOperations, WriteToolDetails, WriteToolInput, create_write_details,
};

use crate::definition::{ToolDefinition, ToolError, ToolFuture};
use crate::file_tool_host::run_local_file_mutation_queue;
use crate::filesystem_policy::{FilesystemPolicyChecker, canonicalize_filesystem_path};
use crate::fs_error_code::{machine_error_fs_code, tool_error_from_machine};
use crate::machine::{ToolMachine, default_tool_machine};
use crate::write_core::{CoreWriteToolOptions, create_core_write_tool_definition};
use maho_machine_ops::{FILESYSTEM_ANSWER_DEADLINE_MS, OpErrorCode, open_tool_file_ms};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::AsyncReadExt;

/// The file's content before the write, read through the identity guard. A refused identity file and a filesystem
/// that does not answer both fail the write now instead of again on the write itself (senpi#6736, senpi#7528).
pub async fn read_local_write_baseline(path: &Path) -> Result<WriteBaseline, ToolError> {
    read_write_baseline_within(path, FILESYSTEM_ANSWER_DEADLINE_MS).await
}

async fn read_write_baseline_within(
    path: &Path,
    deadline_ms: u64,
) -> Result<WriteBaseline, ToolError> {
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    let mut file = match open_tool_file_ms(path, &options, None, deadline_ms).await {
        Ok(file) => file,
        Err(error)
            if error.is_filesystem_not_answering() || error.code == OpErrorCode::PolicyDenied =>
        {
            return Err(tool_error_from_machine(error));
        }
        Err(error) if machine_error_fs_code(&error) == "ENOENT" => {
            return Ok(WriteBaseline::Missing);
        }
        Err(_) => return Ok(WriteBaseline::Unavailable),
    };
    let mut content = Vec::new();
    Ok(match file.read_to_end(&mut content).await {
        Ok(_) => WriteBaseline::present(&content),
        Err(_) => WriteBaseline::Unavailable,
    })
}

pub struct LocalWriteOperations;

impl WriteOperations for LocalWriteOperations {
    fn write_file<'a>(&'a self, path: &'a Path, content: &'a str) -> ToolFuture<'a, ()> {
        Box::pin(async move {
            Ok(tokio::fs::write(path, content)
                .await
                .map_err(|e| crate::definition::node_fs_error(e, "open", path))?)
        })
    }
    fn mkdir<'a>(&'a self, path: &'a Path) -> ToolFuture<'a, ()> {
        Box::pin(async move {
            Ok(tokio::fs::create_dir_all(path)
                .await
                .map_err(|e| crate::definition::node_fs_error(e, "mkdir", path))?)
        })
    }
}

#[derive(Clone, Default)]
pub struct WriteToolOptions {
    pub operations: Option<Arc<dyn WriteOperations>>,
    pub filesystem_policy: Option<FilesystemPolicyChecker>,
    pub machine: Option<ToolMachine>,
}

pub fn create_write_tool_definition(cwd: PathBuf, options: WriteToolOptions) -> ToolDefinition {
    let server_pinned = options.operations.is_some() || options.filesystem_policy.is_some();
    let machine = options.machine.unwrap_or_else(default_tool_machine);
    let mut tool = create_core_write_tool_definition(
        cwd,
        CoreWriteToolOptions {
            machine,
            operations: options.operations,
            filesystem_policy: options.filesystem_policy,
            resolve_path: Some(Arc::new(|path, cwd| {
                crate::path_utils::resolve_to_cwd(path, cwd)
            })),
            dirname: Some(Arc::new(|path| {
                path.parent().unwrap_or(Path::new(".")).to_path_buf()
            })),
            with_mutation_queue: Some(Arc::new(|path, f| {
                Box::pin(async move { run_local_file_mutation_queue(&path, f).await })
            })),
            canonicalize_path: Some(Arc::new(|path| {
                Box::pin(async move { canonicalize_filesystem_path(&path).await })
            })),
            read_baseline: Some(Arc::new(|path| {
                Box::pin(async move { read_local_write_baseline(&path).await })
            })),
        },
    );
    if server_pinned {
        tool.server_pinned = Some(true);
    }
    tool
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn baseline_reads_a_present_file_and_names_a_missing_one() -> std::io::Result<()> {
        // Given
        let directory = tempfile::tempdir()?;
        std::fs::write(directory.path().join("present.txt"), "before")?;
        std::fs::create_dir(directory.path().join("folder"))?;
        // When
        let present = read_local_write_baseline(&directory.path().join("present.txt")).await;
        let missing = read_local_write_baseline(&directory.path().join("missing.txt")).await;
        let folder = read_local_write_baseline(&directory.path().join("folder")).await;
        // Then
        assert_eq!(
            present.expect("a present file answers"),
            WriteBaseline::Present {
                content: "before".into(),
                encoding: Some(crate::text_encoding::TextEncoding::Utf8),
            }
        );
        assert_eq!(
            missing.expect("a missing file answers"),
            WriteBaseline::Missing
        );
        assert_eq!(
            folder.expect("a folder answers"),
            WriteBaseline::Unavailable
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn baseline_fails_the_write_when_the_filesystem_holds_the_open() -> std::io::Result<()> {
        // Given: a FIFO with no writer holds a real open(2) on a blocking-pool thread, the way a stalled mount does
        let directory = tempfile::tempdir()?;
        let held = directory.path().join("held.fifo");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&held)
                .status()?
                .success()
        );
        let bound = std::time::Duration::from_secs(10);
        // When
        let outcome = tokio::time::timeout(bound, read_write_baseline_within(&held, 50)).await;
        // The held open is answered so its blocking-pool thread returns: a writer meets the waiting reader.
        let writer = held.clone();
        tokio::time::timeout(
            bound,
            tokio::task::spawn_blocking(move || {
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(writer)
                    .map(drop)
            }),
        )
        .await
        .expect("the held open was answered within its bound")
        .expect("the opener joined")?;
        // Then
        let error = outcome
            .expect("the baseline settled within its bound")
            .expect_err(
                "a held open fails the write instead of reading as an unavailable baseline",
            );
        assert!(
            matches!(&error, ToolError::Message(message)
                if message.contains("the filesystem did not answer")
                    && message.contains(&held.display().to_string())),
            "{error:?}"
        );
        Ok(())
    }
}
