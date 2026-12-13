use crate::types::HistoryEntry;
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, PoisonError},
    time::SystemTime,
};

const MAX_ENTRIES: usize = 10_000;

struct CachedFile {
    modified: SystemTime,
    len: u64,
    entries: Arc<Vec<HistoryEntry>>,
}

// PERF-DIVERGENCE(packages/coding-agent/src/core/extensions/builtin/history-search/indexer.ts): upstream re-reads and re-parses every session file on each /history open; we keep a process-wide cache of each file's parsed prompts keyed by (path, mtime, len) and only re-read files whose metadata changed.
static FILE_CACHE: LazyLock<Mutex<HashMap<PathBuf, CachedFile>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn directory(path: &Path) -> io::Result<Vec<PathBuf>> {
    match fs::read_dir(path) {
        Ok(entries) => entries
            .map(|entry| entry.map(|entry| entry.path()))
            .collect(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}
fn metadata(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}
fn files(path: &Path) -> io::Result<Vec<(PathBuf, fs::Metadata)>> {
    let mut files = Vec::new();
    for path in directory(path)? {
        if path.extension().is_some_and(|ext| ext == "jsonl")
            && let Some(meta) = metadata(&path)?.filter(fs::Metadata::is_file)
        {
            files.push((path, meta));
        }
    }
    Ok(files)
}
fn file_entries(path: &Path, meta: &fs::Metadata) -> io::Result<Arc<Vec<HistoryEntry>>> {
    let modified = meta.modified().ok();
    let len = meta.len();
    if let Some(modified) = modified {
        let cache = FILE_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(cached) = cache.get(path)
            && cached.modified == modified
            && cached.len == len
        {
            return Ok(Arc::clone(&cached.entries));
        }
    }
    let entries = Arc::new(parse_file(path, &fs::read_to_string(path)?));
    if let Some(modified) = modified {
        FILE_CACHE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                path.to_path_buf(),
                CachedFile {
                    modified,
                    len,
                    entries: Arc::clone(&entries),
                },
            );
    }
    Ok(entries)
}
fn parse_file(path: &Path, text: &str) -> Vec<HistoryEntry> {
    let mut entries = Vec::new();
    let lines: Vec<&str> = text.split('\n').filter(|line| !line.is_empty()).collect();
    let Some(first) = lines.first() else {
        return entries;
    };
    let header: Value = serde_json::from_str(first).unwrap_or(Value::Null);
    let valid_header = header.get("type").and_then(Value::as_str) == Some("session");
    let id = if valid_header {
        header.get("id").and_then(Value::as_str)
    } else {
        None
    }
    .map(str::to_owned)
    .unwrap_or_else(|| {
        path.file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    });
    let cwd = if valid_header {
        header.get("cwd").and_then(Value::as_str).unwrap_or("")
    } else {
        ""
    };
    for line in lines.iter().skip(1).rev() {
        // Only user messages are indexed; any such line contains the JSON string "user".
        if !line.contains("\"user\"") {
            continue;
        }
        let Ok(parsed) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if parsed.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        let message = &parsed["message"];
        if message.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let content = &message["content"];
        let text = match content {
            Value::String(text) => text.clone(),
            Value::Array(parts) => parts
                .iter()
                .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n"),
            _ => continue,
        };
        if text.trim().is_empty()
            || ["[SYSTEM DIRECTIVE", "[system:", "[SYSTEM"]
                .iter()
                .any(|prefix| text.trim_start().starts_with(prefix))
        {
            continue;
        }
        let Some(timestamp) = parsed
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
            .map(|time| time.timestamp_millis())
        else {
            continue;
        };
        entries.push(HistoryEntry {
            text,
            session_id: id.clone(),
            session_file: path.to_string_lossy().into_owned(),
            cwd: cwd.into(),
            timestamp,
        });
    }
    entries
}
pub fn index_sessions(root: &Path) -> io::Result<Vec<HistoryEntry>> {
    let mut discovered = files(root)?;
    for path in directory(root)? {
        if path.extension().is_some_and(|ext| ext == "jsonl") {
            continue;
        }
        if metadata(&path)?.is_some_and(|meta| meta.is_dir()) {
            discovered.extend(files(&path)?);
        }
    }
    discovered.sort_by(|(left, _), (right, _)| right.file_name().cmp(&left.file_name()));
    let mut entries = Vec::new();
    for (path, meta) in &discovered {
        let parsed = file_entries(path, meta)?;
        entries.extend(
            parsed
                .iter()
                .take(MAX_ENTRIES - entries.len())
                .cloned(),
        );
        if entries.len() >= MAX_ENTRIES {
            break;
        }
    }
    // Drop cached files under this root that no longer exist so the cache cannot grow without
    // bound as sessions are deleted.
    let present: HashSet<&Path> = discovered.iter().map(|(path, _)| path.as_path()).collect();
    FILE_CACHE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .retain(|path, _| !path.starts_with(root) || present.contains(path.as_path()));
    let mut unique: Vec<HistoryEntry> = Vec::new();
    let mut positions: HashMap<String, usize> = HashMap::new();
    for entry in entries {
        if let Some(&index) = positions.get(&entry.text) {
            if entry.timestamp > unique[index].timestamp {
                unique[index] = entry;
            }
        } else {
            positions.insert(entry.text.clone(), unique.len());
            unique.push(entry);
        }
    }
    unique.sort_by_key(|entry| std::cmp::Reverse(entry.timestamp));
    Ok(unique)
}
