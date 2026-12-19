use maho_ext_api::ToolResultEvent;
use std::path::{Path, PathBuf};
pub fn is_tracked_tool(name: &str) -> bool {
    super::constants::TRACKED_BUILTIN_TOOLS.contains(&name)
        || super::constants::PATCH_TOOLS.contains(&name)
}
pub fn extract_tool_paths(event: &ToolResultEvent, cwd: &Path) -> Vec<PathBuf> {
    if event.is_error || !is_tracked_tool(&event.tool_name) {
        return Vec::new();
    }
    if super::constants::PATCH_TOOLS.contains(&event.tool_name.as_str()) {
        let mut paths = Vec::new();
        for path in super::apply_patch_paths::get_apply_patch_target_paths(
            event.details.as_ref(),
            &event.input,
        ) {
            let resolved = resolve(&path, cwd);
            if !paths.contains(&resolved) {
                paths.push(resolved);
            }
        }
        return paths;
    }
    let first = match event.tool_name.as_str() {
        "read" | "edit" => event
            .details
            .as_ref()
            .and_then(|details| details.get("filePath")),
        "write" => event.input.get("filePath"),
        _ => None,
    };
    let mut paths = Vec::new();
    for value in [first, event.input.get("path")] {
        if let Some(path) = value
            .and_then(serde_json::Value::as_str)
            .filter(|path| !path.is_empty())
        {
            let resolved = resolve(path, cwd);
            if !paths.contains(&resolved) {
                paths.push(resolved);
            }
        }
    }
    paths
}
fn resolve(path: &str, cwd: &Path) -> PathBuf {
    let path = Path::new(path);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}
