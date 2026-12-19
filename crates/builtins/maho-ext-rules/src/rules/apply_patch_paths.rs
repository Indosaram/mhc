//! Port of omo `hooks/rules-injector/apply-patch-paths.ts` (#13313): the files an
//! `apply_patch` call left in place. Upstream prefers opencode's result
//! `metadata.files`; mhc's counterpart is the tool result's
//! `details.result.appliedFiles` (only hunks that applied, move destinations in
//! place of sources), with deletes named by `details.result.details.appliedOperations`.
//! The patch headers are the fallback when the result carries no file list.
use serde_json::Value;

const PATCH_TEXT_FIELDS: &[&str] = &["patchText", "input", "patch"];
const ADD_HEADER: &str = "*** Add File:";
const UPDATE_HEADER: &str = "*** Update File:";
const MOVE_HEADER: &str = "*** Move to:";

/// Paths from mhc's apply_patch result details (`result.appliedFiles`, minus deleted
/// files), or None when the details carry no file list. A present but empty list is
/// kept: every hunk failed, so nothing was left in place.
fn read_result_paths(details: Option<&Value>) -> Option<Vec<String>> {
    let result = details?.get("result")?;
    let applied = result.get("appliedFiles")?.as_array()?;
    let deleted: Vec<&str> = result
        .pointer("/details/appliedOperations")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|operation| operation.get("preview"))
        .filter(|preview| preview.get("operation").and_then(Value::as_str) == Some("delete"))
        .filter_map(|preview| preview.get("filePath").and_then(Value::as_str))
        .collect();
    Some(
        applied
            .iter()
            .filter_map(Value::as_str)
            .filter(|path| !deleted.contains(path))
            .map(str::to_owned)
            .collect(),
    )
}

/// Paths from the patch headers; a `*** Move to:` line replaces the update it follows.
fn read_patch_header_paths(args: &Value) -> Vec<String> {
    let Some(text) = PATCH_TEXT_FIELDS
        .iter()
        .find_map(|key| args.get(*key).and_then(Value::as_str))
    else {
        return Vec::new();
    };
    let mut paths: Vec<String> = Vec::new();
    let mut update_index: Option<usize> = None;
    // `str::lines` splits on \n and \r\n, like upstream's `split(/\r?\n/)`.
    for line in text.lines() {
        let header = [ADD_HEADER, UPDATE_HEADER]
            .into_iter()
            .find_map(|header| line.strip_prefix(header).map(|rest| (header, rest)));
        if let Some((header, rest)) = header {
            let path = rest.trim();
            update_index = None;
            if path.is_empty() {
                continue;
            }
            paths.push(path.to_owned());
            if header == UPDATE_HEADER {
                update_index = Some(paths.len() - 1);
            }
        } else if let Some(rest) = line.strip_prefix(MOVE_HEADER) {
            let path = rest.trim();
            if let Some(index) = update_index.filter(|_| !path.is_empty()) {
                paths[index] = path.to_owned();
            }
            update_index = None;
        } else if line.starts_with("*** ") {
            update_index = None;
        }
    }
    paths
}

/// The files an apply_patch call left in place: added and updated files and move
/// targets, never deleted ones. The tool's own result wins over the patch headers.
pub fn get_apply_patch_target_paths(details: Option<&Value>, args: &Value) -> Vec<String> {
    let paths = read_result_paths(details).unwrap_or_else(|| read_patch_header_paths(args));
    let mut unique: Vec<String> = Vec::new();
    for path in paths {
        if !unique.contains(&path) {
            unique.push(path);
        }
    }
    unique
}
