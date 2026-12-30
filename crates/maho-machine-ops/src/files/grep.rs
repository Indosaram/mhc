//! Port of `packages/machine-ops/src/files/grep.ts`.

use crate::errors::{MachineOpError, OpErrorCode};
use crate::files::identity_access::{check_identity_access, open_tool_file};
use crate::files::identity_walk::{IdentityWalk, identity_walk};
use crate::types::{AbortSignal, GrepMatch, GrepResult};
use regex::Regex;
use std::collections::VecDeque;
use std::io::Read;
use std::path::{Path, PathBuf};
use tokio::io::AsyncReadExt;

const DEFAULT_LIMIT: usize = 100;
const MAX_LINE_CHARS: usize = 500;
const WALK_SKIP: &[&str] = &[".git", "node_modules"];

fn slice_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

/// Regular-expression search of one file or a directory tree; symlinks are never followed.
pub async fn local_grep(
    root: &Path,
    pattern: &str,
    limit: Option<usize>,
    read_max_bytes: Option<usize>,
    signal: &AbortSignal,
) -> Result<GrepResult, MachineOpError> {
    let regex = Regex::new(pattern).map_err(|err| {
        MachineOpError::new(
            OpErrorCode::InvalidPattern,
            format!("invalid pattern: {err}"),
        )
    })?;
    let effective_limit = limit.unwrap_or(DEFAULT_LIMIT);
    if effective_limit == 0 {
        return Err(MachineOpError::new(
            OpErrorCode::InvalidArgument,
            "limit must be a positive integer",
        ));
    }

    check_identity_access(root, None).await?;
    let walk = identity_walk(root).await?;
    let info = tokio::fs::metadata(root)
        .await
        .map_err(|err| MachineOpError::from_io(&err, Some("stat"), Some(root)))?;

    let mut files: Vec<PathBuf> = Vec::new();
    if info.is_file() {
        if let Some(max_bytes) = read_max_bytes
            && info.len() > max_bytes as u64
        {
            return Err(MachineOpError::new(
                OpErrorCode::LimitExceeded,
                format!(
                    "{} is {} bytes, above the {max_bytes}-byte read limit",
                    root.display(),
                    info.len()
                ),
            ));
        }
        files.push(root.to_path_buf());
    } else {
        let mut pending = VecDeque::new();
        pending.push_back(root.to_path_buf());
        while let Some(dir) = pending.pop_front() {
            let Ok(mut rd) = tokio::fs::read_dir(&dir).await else {
                continue;
            };
            while let Ok(Some(dirent)) = rd.next_entry().await {
                let name = dirent.file_name();
                if WALK_SKIP.contains(&name.to_string_lossy().as_ref()) {
                    continue;
                }
                let full = dirent.path();
                if walk.hidden(&walk.start.join(full.strip_prefix(root).unwrap_or(&full))) {
                    continue;
                }
                let Ok(ft) = dirent.file_type().await else {
                    continue;
                };
                if ft.is_dir() {
                    pending.push_back(full);
                } else if ft.is_file() {
                    files.push(full);
                }
            }
        }
    }

    let mut matches: Vec<GrepMatch> = Vec::new();
    for (file_index, file) in files.into_iter().enumerate() {
        if signal.is_aborted() {
            return Err(MachineOpError::new(
                OpErrorCode::Aborted,
                "Operation aborted",
            ));
        }
        if file_index > 0 && file_index % 64 == 0 {
            tokio::task::yield_now().await;
        }
        let content = match read_grep_file(&file, root, &walk, read_max_bytes).await {
            Ok(Some(content)) => content,
            Ok(None) => continue,
            Err(error) if file == root => return Err(error),
            // SAFETY-DIVERGENCE(packages/machine-ops/src/files/grep.ts): upstream fails the whole search on an identity
            // file or a hard link to one met by the walk; here it is skipped unread (docs/divergences.md,
            // IDENTITY-SHARED-HOME). Named as the root it is still refused above.
            Err(_) => continue,
        };
        if content.contains(&0) {
            continue;
        }
        let text = String::from_utf8_lossy(&content);
        for (index, line) in text.split('\n').enumerate() {
            if !regex.is_match(line) {
                continue;
            }
            if matches.len() >= effective_limit {
                return Ok(GrepResult {
                    matches,
                    truncated: true,
                });
            }
            matches.push(GrepMatch {
                path: file.clone(),
                line: index + 1,
                text: slice_chars(line, MAX_LINE_CHARS),
            });
        }
    }

    Ok(GrepResult {
        matches,
        truncated: false,
    })
}

/// The bytes of one searched file, read through the identity guard; `None` skips a non-root file above the limit.
async fn read_grep_file(
    file: &Path,
    root: &Path,
    walk: &IdentityWalk,
    read_max_bytes: Option<usize>,
) -> Result<Option<Vec<u8>>, MachineOpError> {
    if file == root {
        let mut options = tokio::fs::OpenOptions::new();
        options.read(true);
        let mut handle = open_tool_file(file, &options, None).await?;
        let mut content = Vec::new();
        handle
            .read_to_end(&mut content)
            .await
            .map_err(|err| MachineOpError::from_io(&err, Some("read"), Some(file)))?;
        return Ok(Some(content));
    }

    let (mut handle, meta) = walk.open_walked_read_file(file).await?;
    if let Some(max_bytes) = read_max_bytes
        && meta.len() > max_bytes as u64
    {
        return Ok(None);
    }
    let mut content = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    handle
        .read_to_end(&mut content)
        .map_err(|err| MachineOpError::from_io(&err, Some("read"), Some(file)))?;
    Ok(Some(content))
}
