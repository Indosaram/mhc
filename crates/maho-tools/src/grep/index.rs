use super::{engine::*, pattern::search_pattern, rg::paths::path_order};
use crate::{
    definition::*,
    filesystem_policy::*,
    machine::{ToolMachine, default_tool_machine},
};
use maho_machine_ops::OpName;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc, time::Instant};
#[derive(Clone, Deserialize)]
#[serde(untagged)]
pub enum Strings {
    One(String),
    Many(Vec<String>),
}
impl Strings {
    fn into_vec(self) -> Vec<String> {
        match self {
            Self::One(s) => vec![s],
            Self::Many(v) => v,
        }
    }
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GrepToolInput {
    pub pattern: String,
    pub path: Option<Strings>,
    pub glob: Option<Strings>,
    pub r#type: Option<String>,
    pub ignore_case: Option<bool>,
    pub literal: Option<bool>,
    pub multiline: Option<bool>,
    #[serde(default, deserialize_with = "crate::json_usize::option_u32")]
    pub context: Option<u32>,
    #[serde(default, deserialize_with = "crate::json_usize::option_u32")]
    pub before: Option<u32>,
    #[serde(default, deserialize_with = "crate::json_usize::option_u32")]
    pub after: Option<u32>,
    pub mode: Option<String>,
    pub limit: Option<f64>,
    pub skip: Option<f64>,
    #[serde(default, deserialize_with = "crate::json_usize::option_u32")]
    pub timeout_ms: Option<u32>,
    pub resume: Option<String>,
    pub hidden: Option<bool>,
    pub gitignore: Option<bool>,
}
#[derive(Clone, Default)]
pub struct GrepToolOptions {
    pub filesystem_policy: Option<FilesystemPolicyChecker>,
    pub machine: Option<ToolMachine>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GrepToolMatch {
    pub path: String,
    pub line: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column: Option<u32>,
    pub text: String,
    pub is_context: bool,
    pub truncated: bool,
}
impl From<&GrepEngineMatch> for GrepToolMatch {
    fn from(row: &GrepEngineMatch) -> Self {
        Self {
            path: row.path.clone(),
            line: row.line,
            column: row.column,
            text: row.text.clone(),
            is_context: row.is_context,
            truncated: row.truncated,
        }
    }
}
#[derive(Clone, Serialize)]
pub struct FileMatch {
    pub path: String,
    pub count: Option<u32>,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GrepToolDetails {
    pub version: u8,
    pub engine: String,
    pub status: String,
    /// False when a timeout left candidate files (or parts of them) unsearched; status is then "partial".
    pub complete: bool,
    /// Pass as `resume` to continue a timed-out walk after its last covered file; None when there is nothing to resume.
    pub resume: Option<String>,
    /// The `resume` this call continued from, if any.
    pub resumed_after: Option<String>,
    pub timeout_ms: u32,
    pub cwd: String,
    pub paths: Vec<String>,
    pub matches: Vec<GrepToolMatch>,
    pub file_matches: Vec<FileMatch>,
    pub match_count: Option<u32>,
    pub file_count: usize,
    pub skip: u32,
    pub next_skip: Option<u32>,
    pub file_limit_reached: bool,
    pub per_file_limit_reached: bool,
    pub total_limit_reached: bool,
    pub scan: Value,
    pub lines_truncated: bool,
}
fn scan_value(scan: &GrepEngineResult) -> Value {
    json!({"counts":{"matches":scan.counts.matches,"files":scan.counts.files,"exact":scan.counts.exact},"filesSearched":scan.files_searched,
        "filesTotal":scan.files_total,"resumeAfter":scan.resume_after,
        "limitReached":scan.limit_reached,"perFileLimitReached":scan.per_file_limit_reached,"skippedBinary":scan.skipped_binary,"missingPaths":scan.missing_paths,
        "warnings":scan.warnings.iter().map(|w| json!({"path":w.path,"code":w.code,"message":w.message})).collect::<Vec<_>>(),
        "timedOut":scan.timed_out,"elapsedMs":scan.elapsed_ms,"effectivePattern":scan.effective_pattern,"patternKind":scan.pattern_kind,"regexEngine":scan.regex_engine})
}
/// `Number.isInteger`.
fn is_integer(value: f64) -> bool {
    value.is_finite() && value.fract() == 0.0
}
pub fn create_grep_tool_definition(cwd: PathBuf, options: GrepToolOptions) -> ToolDefinition {
    let server_pinned = options.filesystem_policy.is_some();
    let machine = options.machine.unwrap_or_else(default_tool_machine);
    let execute: ToolExecutor = Arc::new(move |call| {
        let cwd = cwd.clone();
        let policy = options.filesystem_policy.clone();
        let machine = machine.clone();
        Box::pin(async move {
            let started = Instant::now();
            let input: GrepToolInput = serde_json::from_value(call.params)?;
            if input.pattern.is_empty() {
                return Err(ToolError::Message("Pattern must not be empty".into()));
            }
            if let Some(admitted) = machine.begin(
                OpName::FilesGrep,
                json!({ "pattern": input.pattern, "path": input.path.as_ref().map(|p| match p { Strings::One(s) => json!(s), Strings::Many(v) => json!(v) }) }),
                Some(&call.signal),
            ) {
                admitted.await?;
            }
            let requested = input
                .path
                .map(Strings::into_vec)
                .unwrap_or_else(|| vec![".".into()]);
            if requested.is_empty() || requested.iter().any(String::is_empty) {
                return Err(ToolError::Message(
                    "path must be a non-empty string or array of non-empty strings".into(),
                ));
            }
            let limit = input.limit.unwrap_or(100.0);
            let requested_skip = input.skip.unwrap_or(0.0);
            if !is_integer(requested_skip) || requested_skip < 0.0 {
                return Err(ToolError::Message(
                    "skip must be a non-negative integer".into(),
                ));
            }
            if !is_integer(limit) || limit <= 0.0 {
                return Err(ToolError::Message(
                    "limit must be a positive integer".into(),
                ));
            }
            if input.resume.as_deref() == Some("") {
                return Err(ToolError::Message(
                    "resume must be a non-empty string".into(),
                ));
            }
            let timeout_ms = input.timeout_ms.unwrap_or(30000);
            let (limit, requested_skip) = (
                limit.min(f64::from(u32::MAX)) as u32,
                requested_skip.min(f64::from(u32::MAX)) as u32,
            );
            let cwd = call
                .context
                .map_or(cwd.as_path(), ToolContext::cwd)
                .to_path_buf();
            let super::roots::GrepRoots {
                paths,
                missing_paths: missing,
                line_start,
                line_end,
                single_file,
            } = super::roots::resolve_grep_roots(&machine, &requested, &cwd, policy.as_ref())
                .await?;
            let skip = if single_file { 0 } else { requested_skip };
            let page_size = limit.min(20);
            let cap = if single_file { 200 } else { 20 };
            let mode = match input.mode.as_deref().unwrap_or("content") {
                "content" => GrepMode::Content,
                "count" => GrepMode::Count,
                "files" => GrepMode::Files,
                other => return Err(ToolError::Message(format!("Invalid grep mode: {other}"))),
            };
            let before = input.before.or(input.context).unwrap_or(0);
            let after = input.after.or(input.context).unwrap_or(0);
            let request = GrepEngineRequest {
                multiline: Some(input.multiline.unwrap_or_else(|| {
                    input.pattern.contains('\n') || input.pattern.contains("\\n")
                })),
                pattern: input.pattern,
                paths: paths.clone(),
                cwd: cwd.to_string_lossy().into_owned(),
                glob: input.glob.map(Strings::into_vec),
                r#type: input.r#type,
                ignore_case: input.ignore_case,
                literal: input.literal,
                hidden: input.hidden,
                gitignore: input.gitignore,
                context_before: Some(before),
                context_after: Some(after),
                max_columns: Some(500),
                timeout_ms: Some(timeout_ms),
                resume_after: input.resume.clone(),
                line_start,
                line_end,
                mode: Some(mode),
                ..Default::default()
            };
            super::select_engine::resolve_grep_engine()?;
            let mut preselection = None;
            let mut selected = Vec::new();
            let mut more = false;
            if !single_file {
                let mut first = request.clone();
                first.mode = Some(GrepMode::Files);
                first.max_count = Some(skip.saturating_add(page_size).saturating_add(1));
                // Keep part of the budget so a walk that times out still leaves time to read the files it found.
                first.timeout_ms = Some(if mode == GrepMode::Files {
                    timeout_ms
                } else {
                    timeout_ms - (timeout_ms / 10).min(3000)
                });
                let result = search_pattern(first, &call.signal)
                    .await
                    .map_err(|e| ToolError::Message(e.to_string()))?;
                selected = result
                    .file_counts
                    .iter()
                    .skip(skip as usize)
                    .take(page_size as usize)
                    .map(|f| f.path.clone())
                    .collect();
                more = result.file_counts.len() > skip as usize + selected.len();
                preselection = Some(result);
            }
            let result = if !single_file && (selected.is_empty() || mode == GrepMode::Files) {
                let mut result = preselection
                    .clone()
                    .ok_or_else(|| ToolError::Message("Missing grep preselection".into()))?;
                if !selected.is_empty() {
                    result.file_counts = result
                        .file_counts
                        .into_iter()
                        .skip(skip as usize)
                        .take(page_size as usize)
                        .collect();
                }
                result
            } else {
                let mut second = request.clone();
                second.resume_after = None;
                if !single_file {
                    second.paths = selected
                        .iter()
                        .map(|p| cwd.join(p).to_string_lossy().into_owned())
                        .collect();
                }
                second.max_count_per_file = if mode == GrepMode::Content {
                    Some(cap + 1)
                } else {
                    None
                };
                second.timeout_ms = Some(timeout_ms.saturating_sub(
                    u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX),
                ));
                search_pattern(second, &call.signal)
                    .await
                    .map_err(|e| ToolError::Message(e.to_string()))?
            };
            let mut matches = Vec::new();
            let mut file_matches = Vec::new();
            let mut per_file = false;
            let mut total_limit = false;
            if mode == GrepMode::Content {
                let page = super::admit::admit_content(&result.matches, limit, cap, before, after);
                matches = page.matches;
                file_matches = page.file_matches;
                per_file = page.per_file_limit_reached;
                total_limit = page.total_limit_reached;
            } else if single_file || !selected.is_empty() {
                file_matches = result
                    .file_counts
                    .iter()
                    .map(|f| FileMatch {
                        path: f.path.clone(),
                        count: f.count,
                    })
                    .collect();
            }
            let had_preselection = preselection.is_some();
            let walk = preselection.as_ref().unwrap_or(&result);
            let (walk_timed_out, walk_resume_after) = (walk.timed_out, walk.resume_after.clone());
            if had_preselection && result.timed_out && mode != GrepMode::Files {
                // Files the walk matched but the timed-out second phase never read stay visible, listed by path.
                for path in &selected {
                    if result
                        .resume_after
                        .as_deref()
                        .is_none_or(|read| path_order(path, read).is_gt())
                    {
                        file_matches.push(FileMatch {
                            path: path.clone(),
                            count: None,
                        });
                    }
                }
            }
            let mut scan = preselection.unwrap_or_else(|| result.clone());
            scan.missing_paths = missing;
            scan.elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
            scan.effective_pattern = result.effective_pattern;
            scan.pattern_kind = result.pattern_kind;
            scan.regex_engine = result.regex_engine;
            scan.timed_out |= result.timed_out;
            if result.timed_out && had_preselection {
                scan.warnings.extend(result.warnings.iter().cloned());
            }
            let partial = scan.timed_out;
            // Everything up to the cursor has been reported; a full page resumes after its last file.
            let resume = if more && scan.timed_out {
                selected.last().cloned()
            } else if walk_timed_out {
                walk_resume_after.or_else(|| input.resume.clone())
            } else {
                None
            };
            let engine = if scan.regex_engine == "pcre2"
                || std::env::var("SENPI_GREP_ENGINE").as_deref() == Ok("rg")
            {
                "rg"
            } else {
                "native"
            };
            let details = GrepToolDetails {
                version: 1,
                engine: engine.into(),
                status: if partial {
                    "partial"
                } else if !file_matches.is_empty() {
                    "ok"
                } else if skip > 0 {
                    "pageEnd"
                } else {
                    "noMatch"
                }
                .into(),
                complete: !partial,
                resume,
                resumed_after: input.resume.clone(),
                timeout_ms,
                cwd: request.cwd,
                paths,
                match_count: if mode == GrepMode::Files {
                    None
                } else {
                    Some(file_matches.iter().map(|f| f.count.unwrap_or(0)).sum())
                },
                file_count: file_matches.len(),
                skip,
                next_skip: more.then_some(skip + selected.len() as u32),
                file_limit_reached: more,
                per_file_limit_reached: per_file,
                total_limit_reached: total_limit,
                scan: scan_value(&scan),
                lines_truncated: matches.iter().any(|r| r.truncated),
                matches,
                file_matches,
            };
            Ok(ToolResult {
                content: super::format::format_grep_content(&details),
                details: Some(serde_json::to_value(details)?),
                structured_content: None,
                is_error: None,
            })
        })
    });
    let mut tool = ToolDefinition::new(
        "grep",
        "Search file contents with tool.grep({ pattern, path }) inside eval. Supports regex/literal patterns, file pages with skip, context, count/files modes, and structured results. Respects .gitignore. A search that timed out or could not cover every file is never a no-match answer: its first line starts with INCOMPLETE, states why and how many candidate files were searched, and details.complete is false; pass the resume value it gives as resume (same pattern and path) to continue the ordered walk after the last file it covered.",
        json!({"type":"object","properties":{"pattern":{"type":"string"},"path":{"oneOf":[{"type":"string"},{"type":"array","items":{"type":"string"}}]},"limit":{"type":"number"},"skip":{"type":"number"}},"required":["pattern"]}),
        execute,
    );
    tool.workspace_effect = Some(crate::definition::ToolWorkspaceEffect::Read);
    tool.parameters["properties"]["glob"] =
        json!({"oneOf":[{"type":"string"},{"type":"array","items":{"type":"string"}}]});
    for name in ["ignoreCase", "literal", "multiline", "hidden", "gitignore"] {
        tool.parameters["properties"][name] = json!({"type":"boolean"});
    }
    for name in ["context", "before", "after", "timeoutMs"] {
        tool.parameters["properties"][name] = json!({"type":"number"});
    }
    tool.parameters["properties"]["type"] = json!({"type":"string"});
    tool.parameters["properties"]["resume"] = json!({"type":"string"});
    tool.parameters["properties"]["mode"] =
        json!({"type":"string","enum":["content","count","files"]});
    tool.prompt_guidelines = Some(vec!["Use tool.grep for content search instead of rg/grep in a shell; paginate with skip and narrow with glob/path when a page is full".into()]);
    tool.exposure = Some(ToolExposure::Eval);
    tool.prompt_snippet = Some("Search file contents (regex/literal) across paths with structured results; respects .gitignore".into());
    if server_pinned {
        tool.server_pinned = Some(true);
    }
    tool
}
