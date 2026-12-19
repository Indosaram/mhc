use crate::{
    definition::ToolError, filesystem_policy::*, fs_error_code::tool_error_from_machine,
    machine::ToolMachine,
};
use maho_machine_ops::{EntryType, OpErrorCode, StatRequest};
use std::path::{Path, PathBuf};

/// Path probe through the shared operation layer; the search engine itself stays in this tool. The probe ignores
/// abort, as the plain stat it replaces did: the engine observes the signal.
async fn path_stat(machine: &ToolMachine, path: &Path) -> Result<Option<bool>, ToolError> {
    let ctx = machine.context(None, None);
    match machine
        .ops()
        .files()
        .stat(
            StatRequest {
                path: path.to_string_lossy().into_owned(),
                access: None,
            },
            &ctx,
        )
        .await
    {
        Ok(info) => Ok(Some(info.entry_type == EntryType::File)),
        Err(err) if err.code == OpErrorCode::NotFound => Ok(None),
        Err(err) => Err(tool_error_from_machine(err)),
    }
}
pub struct GrepRoots {
    pub paths: Vec<String>,
    pub missing_paths: Vec<String>,
    pub line_start: Option<u32>,
    pub line_end: Option<u32>,
    pub single_file: bool,
}

/// Resolves requested paths and `<file>:L1-L2` selectors, applying the filesystem policy before any search.
pub async fn resolve_grep_roots(
    machine: &ToolMachine,
    requested: &[String],
    cwd: &Path,
    policy: Option<&FilesystemPolicyChecker>,
) -> Result<GrepRoots, ToolError> {
    // senpi#7528 (identity-read.ts): a grep root that is, aliases or lies inside a protected identity is refused
    // before the engine opens anything.
    for raw in requested {
        let root = crate::path_utils::resolve_to_cwd(raw, cwd);
        maho_machine_ops::check_identity_access(&root, None)
            .await
            .map_err(crate::fs_error_code::tool_error_from_machine)?;
        if tokio::fs::metadata(&root).await.is_ok_and(|m| m.is_dir()) {
            maho_machine_ops::identity_walk(&root)
                .await
                .map_err(crate::fs_error_code::tool_error_from_machine)?;
        }
    }
    let mut paths = Vec::new();
    let mut missing = Vec::new();
    let mut single_file = false;
    let mut line_start = None;
    let mut line_end = None;
    for raw in requested {
        let mut path = crate::path_utils::resolve_to_cwd(raw, cwd);
        let mut info = path_stat(machine, &path).await?;
        if info.is_none()
            && let Some((prefix, range)) = path.to_string_lossy().rsplit_once(":L")
            && let Some((start, end)) = range.split_once('-')
            && let (Ok(start), Ok(end)) = (
                start.parse::<u32>(),
                end.trim_start_matches('L').parse::<u32>(),
            )
            && path_stat(machine, Path::new(prefix)).await? == Some(true)
        {
            if requested.len() != 1 || start == 0 || end < start {
                return Err(ToolError::Message("Invalid line selector".into()));
            }
            let selected = PathBuf::from(prefix);
            line_start = Some(start);
            line_end = Some(end);
            info = Some(true);
            path = selected;
        }
        check_filesystem_policy(policy, &path, FilesystemOperation::Enumerate, "grep").await?;
        match info {
            Some(is_file) => {
                single_file = is_file;
                paths.push(path.to_string_lossy().into_owned());
            }
            None => missing.push(path.to_string_lossy().into_owned()),
        }
    }
    if paths.is_empty() {
        return Err(ToolError::Message(format!(
            "Path not found: {}",
            missing.join(", ")
        )));
    }
    single_file &= paths.len() == 1;
    Ok(GrepRoots {
        paths,
        missing_paths: missing,
        line_start,
        line_end,
        single_file,
    })
}
