use crate::{
    definition::*,
    filesystem_policy::*,
    fs_error_code::tool_error_from_machine,
    machine::{ToolMachine, default_tool_machine},
    model_only_text::model_only_text,
    truncate::*,
};
use maho_machine_ops::{EntryType, ListRequest, OpName, StatRequest};
use serde::Deserialize;
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
pub trait LsOperations: Send + Sync {
    fn exists<'a>(&'a self, path: &'a Path) -> ToolFuture<'a, bool>;
    fn is_directory<'a>(&'a self, path: &'a Path) -> ToolFuture<'a, bool>;
    fn readdir<'a>(&'a self, path: &'a Path) -> ToolFuture<'a, Vec<String>>;
    /// Per-entry type from the directory scan itself, avoiding one `stat` per name.
    fn readdir_typed<'a>(&'a self, path: &'a Path) -> ToolFuture<'a, Vec<(String, Option<bool>)>> {
        Box::pin(async move {
            let names = self.readdir(path).await?;
            let mut entries = Vec::with_capacity(names.len());
            for name in names {
                let directory = self.is_directory(&path.join(&name)).await.ok();
                entries.push((name, directory));
            }
            Ok(entries)
        })
    }
}
pub struct LocalLsOperations;
impl LsOperations for LocalLsOperations {
    fn exists<'a>(&'a self, path: &'a Path) -> ToolFuture<'a, bool> {
        Box::pin(async move { Ok(tokio::fs::metadata(path).await.is_ok()) })
    }
    fn is_directory<'a>(&'a self, path: &'a Path) -> ToolFuture<'a, bool> {
        Box::pin(async move {
            Ok(tokio::fs::metadata(path)
                .await
                .map_err(|e| node_fs_error(e, "stat", path))?
                .is_dir())
        })
    }
    fn readdir<'a>(&'a self, path: &'a Path) -> ToolFuture<'a, Vec<String>> {
        Box::pin(async move {
            let mut entries = tokio::fs::read_dir(path)
                .await
                .map_err(|e| node_fs_error(e, "scandir", path))?;
            let mut names = Vec::new();
            while let Some(entry) = entries.next_entry().await? {
                names.push(entry.file_name().to_string_lossy().into_owned());
            }
            Ok(names)
        })
    }
    fn readdir_typed<'a>(&'a self, path: &'a Path) -> ToolFuture<'a, Vec<(String, Option<bool>)>> {
        Box::pin(async move {
            let mut entries = tokio::fs::read_dir(path)
                .await
                .map_err(|e| node_fs_error(e, "scandir", path))?;
            let mut typed = Vec::new();
            while let Some(entry) = entries.next_entry().await? {
                let directory = entry.file_type().await.map(|kind| kind.is_dir()).ok();
                typed.push((entry.file_name().to_string_lossy().into_owned(), directory));
            }
            Ok(typed)
        })
    }
}
const ASCII_PUNCTUATION_ORDER: &str = " _-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";
fn collation_elements(text: &str) -> (Vec<(u8, u32)>, Vec<u32>) {
    use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
    let (mut primary, mut secondary) = (Vec::new(), Vec::new());
    for c in text.nfd() {
        if is_combining_mark(c) {
            if let Some(last) = secondary.last_mut() {
                *last = u32::from(c);
            }
            continue;
        }
        let weight = if let Some(index) = ASCII_PUNCTUATION_ORDER.find(c) {
            (0, u32::try_from(index).unwrap_or(u32::MAX))
        } else if c.is_alphabetic() {
            (3, u32::from(c))
        } else if let Some(digit) = c.to_digit(10) {
            (2, digit)
        } else {
            (1, u32::from(c))
        };
        primary.push(weight);
        secondary.push(0);
    }
    (primary, secondary)
}
/// Approximates JS `String.prototype.localeCompare` (ICU root collation): punctuation and symbols
/// sort before digits, digits before letters, and accents only break ties between equal base letters.
pub fn locale_compare(a: &str, b: &str) -> std::cmp::Ordering {
    let (left, right) = (collation_elements(a), collation_elements(b));
    left.0
        .cmp(&right.0)
        .then_with(|| left.1.cmp(&right.1))
        .then_with(|| a.cmp(b))
}
struct MachineLsOperations {
    machine: ToolMachine,
    signal: AbortSignal,
}

impl LsOperations for MachineLsOperations {
    fn exists<'a>(&'a self, path: &'a Path) -> ToolFuture<'a, bool> {
        Box::pin(async move {
            let ctx = self.machine.context(Some(&self.signal), None);
            let probe = self
                .machine
                .ops()
                .files()
                .stat(
                    StatRequest {
                        path: path.to_string_lossy().into_owned(),
                        access: None,
                    },
                    &ctx,
                )
                .await;
            match probe {
                Ok(_) => Ok(true),
                // A filesystem that does not answer is not an absence (senpi#6736).
                Err(error) if error.is_filesystem_not_answering() => {
                    Err(tool_error_from_machine(error))
                }
                Err(_) => Ok(false),
            }
        })
    }

    fn is_directory<'a>(&'a self, path: &'a Path) -> ToolFuture<'a, bool> {
        Box::pin(async move {
            let ctx = self.machine.context(Some(&self.signal), None);
            let info = self
                .machine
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
                .map_err(tool_error_from_machine)?;
            Ok(info.entry_type == EntryType::Directory)
        })
    }

    fn readdir<'a>(&'a self, path: &'a Path) -> ToolFuture<'a, Vec<String>> {
        Box::pin(async move {
            let ctx = self.machine.context(Some(&self.signal), None);
            let list = self
                .machine
                .ops()
                .files()
                .list(
                    ListRequest {
                        path: path.to_string_lossy().into_owned(),
                    },
                    &ctx,
                )
                .await
                .map_err(tool_error_from_machine)?;
            Ok(list.entries.into_iter().map(|e| e.name).collect())
        })
    }

    fn readdir_typed<'a>(&'a self, path: &'a Path) -> ToolFuture<'a, Vec<(String, Option<bool>)>> {
        Box::pin(async move {
            let ctx = self.machine.context(Some(&self.signal), None);
            let list = self
                .machine
                .ops()
                .files()
                .list(
                    ListRequest {
                        path: path.to_string_lossy().into_owned(),
                    },
                    &ctx,
                )
                .await
                .map_err(tool_error_from_machine)?;
            let mut out = Vec::with_capacity(list.entries.len());
            for entry in list.entries {
                let dir = match entry.entry_type {
                    EntryType::Directory => Some(true),
                    EntryType::File | EntryType::Other => Some(false),
                    EntryType::Symlink => self.is_directory(&path.join(&entry.name)).await.ok(),
                };
                out.push((entry.name, dir));
            }
            Ok(out)
        })
    }
}

#[derive(Default, Clone)]
pub struct LsToolOptions {
    pub operations: Option<Arc<dyn LsOperations>>,
    pub filesystem_policy: Option<FilesystemPolicyChecker>,
    pub machine: Option<ToolMachine>,
}
#[derive(Deserialize)]
pub struct LsToolInput {
    pub path: Option<String>,
    #[serde(default, deserialize_with = "crate::json_usize::option_usize")]
    pub limit: Option<usize>,
}
pub fn create_ls_tool_definition(cwd: PathBuf, options: LsToolOptions) -> ToolDefinition {
    let server_pinned = options.operations.is_some() || options.filesystem_policy.is_some();
    let custom_ops = options.operations;
    let machine = options.machine.unwrap_or_else(default_tool_machine);
    let policy = options.filesystem_policy;
    let execute: ToolExecutor = Arc::new(move |call| {
        let cwd = cwd.clone();
        let custom_ops = custom_ops.clone();
        let machine = machine.clone();
        let policy = policy.clone();
        Box::pin(async move {
            call.signal.check()?;
            let input: LsToolInput = serde_json::from_value(call.params)?;
            let gate_args = json!({ "path": input.path, "limit": input.limit });
            if let Some(admitted) = machine.begin(OpName::FilesList, gate_args, Some(&call.signal))
            {
                admitted.await?;
            }
            let ops: Arc<dyn LsOperations> = custom_ops.unwrap_or_else(|| {
                Arc::new(MachineLsOperations {
                    machine: machine.clone(),
                    signal: call.signal.clone(),
                })
            });
            let path = crate::path_utils::resolve_to_cwd(
                input
                    .path
                    .as_deref()
                    .filter(|p| !p.is_empty())
                    .unwrap_or("."),
                call.context.map_or(cwd.as_path(), ToolContext::cwd),
            );
            let limit = input.limit.unwrap_or(500);
            let work = async {
                check_filesystem_policy(
                    policy.as_ref(),
                    &path,
                    FilesystemOperation::Enumerate,
                    "ls",
                )
                .await?;
                if !ops.exists(&path).await? {
                    return Err(ToolError::Message(format!(
                        "Path not found: {}",
                        path.display()
                    )));
                }
                if !ops.is_directory(&path).await? {
                    return Err(ToolError::Message(format!(
                        "Not a directory: {}",
                        path.display()
                    )));
                }
                let entries = ops
                    .readdir_typed(&path)
                    .await
                    .map_err(|e| ToolError::Message(format!("Cannot read directory: {e}")))?;
                // Keyed once per entry: (collation elements, lowercase) orders exactly like `locale_compare`.
                let mut keyed: Vec<(_, String, Option<bool>)> = entries
                    .into_iter()
                    .map(|(entry, directory)| {
                        let lower = entry.to_lowercase();
                        ((collation_elements(&lower), lower), entry, directory)
                    })
                    .collect();
                keyed.sort_by(|a, b| a.0.cmp(&b.0));
                let mut results = Vec::new();
                let mut limited = false;
                for (_, entry, directory) in keyed {
                    if results.len() >= limit {
                        limited = true;
                        break;
                    }
                    if let Some(directory) = directory {
                        results.push(format!("{entry}{}", if directory { "/" } else { "" }));
                    }
                }
                if results.is_empty() {
                    return Ok(ToolResult::text("(empty directory)"));
                }
                let truncated = truncate_head(
                    &results.join("\n"),
                    TruncationOptions {
                        max_lines: usize::MAX,
                        ..Default::default()
                    },
                );
                let mut details = serde_json::Map::new();
                let mut notices = Vec::new();
                if limited {
                    details.insert("entryLimitReached".into(), json!(limit));
                    notices.push(format!(
                        "{limit} entries limit reached. Use limit={} for more",
                        limit.saturating_mul(2)
                    ));
                }
                if truncated.truncated {
                    details.insert("truncation".into(), json!(truncated));
                    notices.push(format!("{} limit reached", format_size(DEFAULT_MAX_BYTES)));
                }
                let mut content = vec![ToolContent::text(format!(
                    "{}{}",
                    truncated.content,
                    if notices.is_empty() { "" } else { "\n" }
                ))];
                if !notices.is_empty() {
                    content.push(model_only_text(format!("[{}]", notices.join(". "))));
                }
                Ok(ToolResult {
                    content,
                    details: if details.is_empty() {
                        None
                    } else {
                        Some(details.into())
                    },
                    structured_content: None,
                    is_error: None,
                })
            };
            tokio::select! { result = work => result, () = call.signal.cancelled() => Err(ToolError::Aborted) }
        })
    });
    let mut tool = ToolDefinition::new(
        "ls",
        "List directory contents. Returns entries sorted alphabetically, with '/' suffix for directories. Includes dotfiles. Output is truncated to 500 entries or 50KB (whichever is hit first).",
        json!({"type":"object","properties":{"path":{"type":"string","description":"Directory to list (default: current directory)"},"limit":{"type":"number","description":"Maximum number of entries to return (default: 500)"}}}),
        execute,
    );
    tool.workspace_effect = Some(crate::definition::ToolWorkspaceEffect::Read);
    tool.prompt_snippet = Some("List directory contents".into());
    if server_pinned {
        tool.server_pinned = Some(true);
    }
    tool
}

#[cfg(test)]
mod ls_input_tests {
    use super::*;
    fn parse(extra: serde_json::Value) -> Result<LsToolInput, serde_json::Error> {
        let mut params = serde_json::json!({});
        if let (Some(target), Some(source)) = (params.as_object_mut(), extra.as_object()) {
            target.extend(source.clone());
        }
        serde_json::from_value(params)
    }
    #[test]
    fn limit_accepts_integral_numbers_and_rejects_others() {
        assert_eq!(
            parse(serde_json::json!({"limit": 100.0}))
                .expect("100.0")
                .limit,
            Some(100)
        );
        assert_eq!(
            parse(serde_json::json!({"limit": 7})).expect("7").limit,
            Some(7)
        );
        assert!(parse(serde_json::json!({"limit": 1.5})).is_err());
        assert!(parse(serde_json::json!({"limit": -1})).is_err());
    }
}
