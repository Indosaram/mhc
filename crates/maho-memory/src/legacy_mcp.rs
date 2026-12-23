//! `mhc --omo-memory-mcp`: the git memory store over stdio MCP, for external MCP configurations that
//! were written against the earlier `omo-memory` server.
//!
//! Behaviour spec: `docs/cleanroom/specs/memory-surface.md` §9. The server name, tool names and
//! parameter names are interface facts; every write goes through the same validation and commit
//! path as the in-session `memory_apply_patch` tool.
use std::io::{BufRead, Write};
use std::path::Path;

use serde_json::{Value, json};

use crate::engine::{EngineConfig, MemoryStore, git_available, identity_for, safe_form};
use crate::engine_tools::{PatchOutcome, apply_patch, search, write_files};

pub const SERVER_NAME: &str = "omo-memory";
pub const PROTOCOL_VERSION: &str = "2024-11-05";
pub const TOOL_NAMES: [&str; 3] = ["memory_apply_patch", "memory", "memory_search"];

const MEMORY_COMMANDS: [&str; 6] = [
    "create",
    "str_replace",
    "insert",
    "delete",
    "rename",
    "update_description",
];

/// The tool list `tools/list` returns.
pub fn tool_definitions() -> Vec<Value> {
    let text = |description: &str| json!({"type": "string", "description": description});
    vec![
        json!({
            "name": "memory_apply_patch",
            "description": "Change the memory repository with an apply_patch envelope whose paths are relative to the repository. The change is validated and committed.",
            "inputSchema": {"type": "object", "properties": {
                "input": text("the patch, from *** Begin Patch to *** End Patch"),
                "reason": text("commit subject"),
                "patch": text("alias of input"),
                "message": text("alias of reason"),
            }},
        }),
        json!({
            "name": "memory",
            "description": "Edit one memory file: create, str_replace, insert, delete, rename or update_description. Each call is validated and committed with `reason` as the subject.",
            "inputSchema": {"type": "object", "properties": {
                "command": {"type": "string", "enum": MEMORY_COMMANDS},
                "reason": text("commit subject"),
                "file_path": text("path relative to the repository, or absolute inside it"),
                "description": text("one-line description for the frontmatter"),
                "file_text": text("body of a new file"),
                "old_string": text("text that occurs exactly once"),
                "new_string": text("replacement text"),
                "insert_line": {"type": "integer", "minimum": 0, "description": "body line to insert after; 0 inserts at the top of the body"},
                "insert_text": text("text to insert"),
                "old_path": text("current path"),
                "new_path": text("new path"),
            }, "required": ["command", "reason"]},
        }),
        json!({
            "name": "memory_search",
            "description": "Search the memory repository and list the best matching files with an excerpt.",
            "inputSchema": {"type": "object", "properties": {
                "query": text("what to look for"),
                "limit": {"type": "integer", "minimum": 1, "maximum": 20},
            }, "required": ["query"]},
        }),
    ]
}

/// `--identity <id>` from the entry arguments.
pub fn parse_args(args: &[String]) -> Result<Option<String>, String> {
    let mut identity = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--identity" => {
                identity = Some(
                    iter.next()
                        .filter(|value| !value.is_empty())
                        .ok_or("--identity needs an id")?
                        .clone(),
                );
            }
            other => return Err(format!("unknown --omo-memory-mcp argument: {other}")),
        }
    }
    Ok(identity)
}

/// The store the server writes to, or why there is none.
pub fn resolve_store(
    root: &Path,
    view: &Value,
    cwd: &Path,
    identity: Option<&str>,
) -> Result<(MemoryStore, EngineConfig), String> {
    if !git_available() {
        return Err("persistent memory is off: git is not available".to_owned());
    }
    let identity = match identity {
        Some(id) => {
            let store = MemoryStore::new(root, id);
            if safe_form(id) != id || !store.paths.repo.join(".git").exists() {
                return Err(format!("no memory store for identity {id}"));
            }
            id.to_owned()
        }
        None => identity_for(view, cwd),
    };
    let store = MemoryStore::new(root, &identity);
    store.open()?;
    let config = EngineConfig::for_identity(view, &identity);
    Ok((store, config))
}

/// One server: its store (or why it has none) and the runtime the patch tool needs.
pub struct LegacyServer {
    store: Result<MemoryStore, String>,
    config: EngineConfig,
    runtime: tokio::runtime::Runtime,
    /// Push threads of the writes so far, joined before the server returns.
    pushes: std::sync::Mutex<Vec<std::thread::JoinHandle<()>>>,
}

fn param<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn required<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    param(args, key)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("missing required parameter: {key}"))
}

fn changed(outcome: &PatchOutcome) -> String {
    outcome.render(false)
}

fn relative(repo: &Path, raw: &str) -> String {
    let path = Path::new(raw);
    if path.is_absolute()
        && let Ok(inside) = path.strip_prefix(repo)
    {
        return inside.to_string_lossy().replace('\\', "/");
    }
    raw.to_owned()
}

fn skill_slug(path: &str) -> Option<&str> {
    path.strip_prefix("skills/")?.strip_suffix("/SKILL.md")
}

fn new_document(path: &str, description: &str, body: &str) -> String {
    let description = crate::frontmatter::render_string_scalar(description);
    let name = skill_slug(path)
        .map(|slug| format!("name: {}\n", crate::frontmatter::render_string_scalar(slug)))
        .unwrap_or_default();
    let mut body = body.to_owned();
    if !body.is_empty() && !body.ends_with('\n') {
        body.push('\n');
    }
    format!("---\n{name}description: {description}\n---\n{body}")
}

fn split_document(text: &str) -> Result<(String, String), String> {
    crate::frontmatter::split_frontmatter(text)
        .ok_or_else(|| "the file has no frontmatter".to_owned())
}

fn insert_after_line(body: &str, line: usize, insert: &str) -> Result<String, String> {
    let lines: Vec<&str> = body.split_inclusive('\n').collect();
    if line > lines.len() {
        return Err(format!(
            "insert_line {line} is past the end of the body ({} lines)",
            lines.len()
        ));
    }
    let mut out = String::new();
    for kept in &lines[..line] {
        out.push_str(kept);
    }
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(insert);
    if !insert.ends_with('\n') {
        out.push('\n');
    }
    for kept in &lines[line..] {
        out.push_str(kept);
    }
    Ok(out)
}

impl LegacyServer {
    /// A server for `store`; `Err` makes every tool call fail with that reason.
    pub fn new(store: Result<MemoryStore, String>) -> Result<Self, String> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("memory MCP runtime: {error}"))?;
        Ok(Self {
            store,
            config: EngineConfig::default(),
            runtime,
            pushes: std::sync::Mutex::default(),
        })
    }

    /// The identity's engine config, which decides where a write is pushed.
    pub fn with_config(mut self, config: EngineConfig) -> Self {
        self.config = config;
        self
    }

    /// Publish a write like every engine commit: the sync remote and the memory-repository mirror.
    fn published(&self, store: &MemoryStore) {
        let started = store.push_in_background(&self.config);
        self.pushes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(started);
    }

    /// Wait for the pushes of every write so far; the process exits right after the last request.
    pub fn finish_pushes(&self) {
        let pushes = std::mem::take(
            &mut *self
                .pushes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for push in pushes {
            if push.join().is_err() {
                crate::engine::warn("memory MCP: a push thread panicked");
            }
        }
    }

    fn store(&self) -> Result<&MemoryStore, String> {
        self.store.as_ref().map_err(Clone::clone)
    }

    fn read(&self, store: &MemoryStore, path: &str) -> Result<String, String> {
        let relative = crate::engine_tools::confined(&store.paths.repo, path)?;
        std::fs::read_to_string(store.paths.repo.join(&relative))
            .map_err(|_| format!("{relative}: no such memory file"))
    }

    /// Run one tool; `Ok` is the result text, `Err` a validation or engine error.
    pub fn call_tool(&self, name: &str, args: &Value) -> Result<String, String> {
        let store = self.store()?;
        match name {
            "memory_apply_patch" => {
                let patch = param(args, "input")
                    .or_else(|| param(args, "patch"))
                    .filter(|patch| !patch.is_empty())
                    .ok_or("missing required parameter: input")?;
                let reason = param(args, "reason")
                    .or_else(|| param(args, "message"))
                    .filter(|reason| !reason.is_empty())
                    .ok_or("missing required parameter: reason")?;
                let outcome = self
                    .runtime
                    .block_on(apply_patch(store, patch, Some(reason)))?;
                self.published(store);
                Ok(changed(&outcome))
            }
            "memory" => self.memory(store, args),
            "memory_search" => {
                let query = required(args, "query")?;
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .map_or(5, |limit| usize::try_from(limit).unwrap_or(5));
                Ok(search(store, query, limit))
            }
            other => Err(format!("Unknown tool: {other}")),
        }
    }

    fn memory(&self, store: &MemoryStore, args: &Value) -> Result<String, String> {
        let command = required(args, "command")?;
        let reason = required(args, "reason")?;
        let fields: &[&str] = match command {
            "create" => &["file_path", "description", "file_text"],
            "str_replace" => &["file_path", "old_string", "new_string"],
            "insert" => &["file_path", "insert_line", "insert_text"],
            "delete" => &["file_path"],
            "rename" => &["old_path", "new_path"],
            "update_description" => &["file_path", "description"],
            other => {
                return Err(format!(
                    "unknown command {other}; use one of {}",
                    MEMORY_COMMANDS.join(", ")
                ));
            }
        };
        if let Some(object) = args.as_object() {
            let unknown: Vec<&str> = object
                .keys()
                .map(String::as_str)
                .filter(|key| !matches!(*key, "command" | "reason") && !fields.contains(key))
                .collect();
            if !unknown.is_empty() {
                return Err(format!("{command} does not take: {}", unknown.join(", ")));
            }
        }
        // Before the read: a write between the two would be lost.
        let writer = store.writer_lock("memory-write-files")?;
        let repo = &store.paths.repo;
        let path_of = |key: &str| required(args, key).map(|raw| relative(repo, raw));
        let changes: Vec<(String, Option<String>)> = match command {
            "create" => {
                let path = path_of("file_path")?;
                if repo.join(&path).exists() {
                    return Err(format!("{path}: the file already exists"));
                }
                let description = required(args, "description")?;
                let body = param(args, "file_text").unwrap_or("");
                vec![(path.clone(), Some(new_document(&path, description, body)))]
            }
            "str_replace" => {
                let path = path_of("file_path")?;
                let old = required(args, "old_string")?;
                let new =
                    param(args, "new_string").ok_or("missing required parameter: new_string")?;
                let text = self.read(store, &path)?;
                match text.matches(old).count() {
                    1 => vec![(path, Some(text.replacen(old, new, 1)))],
                    0 => return Err(format!("{path}: old_string does not occur")),
                    n => {
                        return Err(format!(
                            "{path}: old_string occurs {n} times; it must occur exactly once"
                        ));
                    }
                }
            }
            "insert" => {
                let path = path_of("file_path")?;
                let line = args
                    .get("insert_line")
                    .and_then(Value::as_u64)
                    .and_then(|line| usize::try_from(line).ok())
                    .ok_or("missing required parameter: insert_line")?;
                let insert = required(args, "insert_text")?;
                let (header, body) = split_document(&self.read(store, &path)?)
                    .map_err(|error| format!("{path}: {error}"))?;
                let body = insert_after_line(&body, line, insert)?;
                vec![(path, Some(format!("---\n{header}\n---\n{body}")))]
            }
            "delete" => {
                let path = path_of("file_path")?;
                self.read(store, &path)?;
                vec![(path, None)]
            }
            "rename" => {
                let old = path_of("old_path")?;
                let new = path_of("new_path")?;
                let text = self.read(store, &old)?;
                if repo.join(&new).exists() {
                    return Err(format!("{new}: the file already exists"));
                }
                vec![(old, None), (new, Some(text))]
            }
            _ => {
                let path = path_of("file_path")?;
                let description = required(args, "description")?;
                let (header, body) = split_document(&self.read(store, &path)?)
                    .map_err(|error| format!("{path}: {error}"))?;
                let rendered = crate::frontmatter::render_string_scalar(description);
                let header =
                    crate::description_preflight::replace_description_line(&header, &rendered);
                vec![(path, Some(format!("---\n{header}\n---\n{body}")))]
            }
        };
        let outcome = write_files(store, &writer, &changes, Some(reason))?;
        drop(writer);
        self.published(store);
        Ok(changed(&outcome))
    }

    /// `tools/call` result content; failures set `isError`.
    pub fn call_tool_json(&self, name: &str, args: &Value) -> Value {
        match self.call_tool(name, args) {
            Ok(text) => json!({"content": [{"type": "text", "text": text}]}),
            Err(message) => json!({
                "content": [{"type": "text", "text": message}],
                "isError": true,
            }),
        }
    }

    /// One JSON-RPC request to its response; `None` for notifications.
    pub fn handle_request(&self, request: &Value) -> Option<Value> {
        let method = request.get("method").and_then(Value::as_str).unwrap_or("");
        if method.starts_with("notifications/") || request.get("id").is_none() {
            return None;
        }
        let id = match request.get("id") {
            Some(value @ (Value::String(_) | Value::Number(_) | Value::Null)) => value.clone(),
            _ => Value::Null,
        };
        let ok = |result: Value| json!({"jsonrpc": "2.0", "id": id, "result": result});
        let err = |code: i64, message: String| json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}});
        Some(match method {
            "initialize" => ok(json!({
                "protocolVersion": PROTOCOL_VERSION,
                "serverInfo": {"name": SERVER_NAME, "version": env!("CARGO_PKG_VERSION")},
                "capabilities": {"tools": {}},
            })),
            "ping" => ok(json!({})),
            "tools/list" => ok(json!({"tools": tool_definitions()})),
            "tools/call" => {
                let params = request.get("params").cloned().unwrap_or(Value::Null);
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                if name.is_empty() {
                    return Some(err(-32602, "tools/call requires params.name".into()));
                }
                let args = params
                    .get("arguments")
                    .filter(|value| value.is_object())
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                ok(self.call_tool_json(name, &args))
            }
            other => err(-32601, format!("Unknown method: {other}")),
        })
    }

    /// Serve newline-delimited JSON-RPC from `input` to `output` until EOF.
    pub fn serve(&self, input: impl BufRead, mut output: impl Write) -> std::io::Result<()> {
        for line in input.lines() {
            let line = line?;
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let response = match serde_json::from_str::<Value>(line) {
                Ok(request) => self.handle_request(&request),
                Err(_) => Some(
                    json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "Parse error"}}),
                ),
            };
            if let Some(response) = response {
                writeln!(output, "{response}")?;
                output.flush()?;
            }
        }
        Ok(())
    }
}

/// `mhc --omo-memory-mcp [--identity <id>]` in `cwd`, serving stdin to stdout until EOF.
pub fn run_stdio(args: &[String], cwd: &Path) -> Result<(), String> {
    let identity = parse_args(args)?;
    let env: std::collections::BTreeMap<String, String> = std::env::vars().collect();
    let root = crate::identity_layout::resolve_memory_root(&env, cwd);
    let view = crate::engine::load_engine_view(cwd, &maho_config::process_env());
    let resolved = resolve_store(&root, &view, cwd, identity.as_deref());
    let config = resolved
        .as_ref()
        .map(|(_, config)| config.clone())
        .unwrap_or_default();
    let server = LegacyServer::new(resolved.map(|(store, _)| store))?.with_config(config);
    let stdin = std::io::stdin();
    let served = server
        .serve(stdin.lock(), std::io::stdout().lock())
        .map_err(|error| format!("memory MCP server: {error}"));
    server.finish_pushes();
    served
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(dir: &Path) -> (LegacyServer, MemoryStore) {
        let store = MemoryStore::new(dir, "proj-12345678");
        store.open().expect("open");
        (LegacyServer::new(Ok(store.clone())).expect("server"), store)
    }

    fn commits(store: &MemoryStore) -> usize {
        store
            .git_ok(&store.paths.repo, &["rev-list", "--count", "HEAD"])
            .expect("count")
            .trim()
            .parse()
            .expect("number")
    }

    fn call(server: &LegacyServer, name: &str, args: Value) -> Value {
        server
            .handle_request(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": args}}))
            .expect("a response")["result"]
            .clone()
    }

    #[test]
    fn initialize_names_the_legacy_server_and_lists_three_tools() {
        let dir = tempfile::tempdir().expect("dir");
        let (server, _) = server(dir.path());
        let init = server
            .handle_request(
                &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
            )
            .expect("response");
        assert_eq!(init["result"]["serverInfo"]["name"], "omo-memory");
        assert_eq!(init["result"]["protocolVersion"], PROTOCOL_VERSION);
        let list = server
            .handle_request(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}))
            .expect("response");
        let names: Vec<&str> = list["result"]["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert_eq!(names, TOOL_NAMES);
    }

    #[test]
    fn a_replacement_in_a_converted_file_commits_its_own_line_only() {
        let dir = tempfile::tempdir().expect("dir");
        let (server, store) = server(dir.path());
        let path = "system/human.md";
        let committed = store.committed_text(path).expect("seed");
        let last = committed.lines().last().expect("line");
        std::fs::write(
            store.paths.repo.join(path),
            committed.replace('\n', "\r\n"),
        )
        .expect("write");

        let result = call(
            &server,
            "memory",
            json!({"command": "str_replace", "reason": "r", "file_path": path, "old_string": last, "new_string": "Works at night."}),
        );

        assert!(result.get("isError").is_none(), "{result}");
        let changed = store
            .git_ok(&store.paths.repo, &["diff", "--numstat", "HEAD~1", "HEAD"])
            .expect("diff");
        assert_eq!(changed.trim(), format!("1\t1\t{path}"));
    }

    #[test]
    fn create_commits_one_file_with_its_description() {
        let dir = tempfile::tempdir().expect("dir");
        let (server, store) = server(dir.path());
        let before = commits(&store);
        let result = call(
            &server,
            "memory",
            json!({"command": "create", "reason": "note how releases are cut", "file_path": "notes/release.md", "description": "How releases are cut", "file_text": "From main, tagged."}),
        );
        assert!(result.get("isError").is_none(), "{result}");
        assert_eq!(commits(&store), before + 1);
        let text = store.committed_text("notes/release.md").expect("committed");
        assert!(
            text.starts_with("---\ndescription: How releases are cut\n---\n"),
            "{text}"
        );
        assert!(text.contains("From main, tagged."));
        let subject = store
            .git_ok(&store.paths.repo, &["log", "-1", "--format=%s"])
            .expect("log");
        assert_eq!(subject.trim(), "note how releases are cut");
    }

    /// Given a configured memory-repository mirror, when a legacy MCP client creates a note, then
    /// the commit reaches the mirror once the server's pushes finish.
    #[test]
    fn a_legacy_write_is_pushed_to_the_mirror() {
        let dir = tempfile::tempdir().expect("dir");
        let (server, store) = server(&dir.path().join("mem"));
        let mirror = dir.path().join("mirror.git");
        let created = std::process::Command::new("git")
            .args(["init", "-q", "--bare"])
            .arg(&mirror)
            .status()
            .expect("git");
        assert!(created.success());
        crate::mirror::set_url(&store, &mirror.to_string_lossy()).expect("url");
        let result = call(
            &server,
            "memory",
            json!({"command": "create", "reason": "note how releases are cut", "file_path": "notes/release.md", "description": "How releases are cut", "file_text": "From main, tagged."}),
        );
        assert!(result.get("isError").is_none(), "{result}");
        server.finish_pushes();
        let pushed = std::process::Command::new("git")
            .args(["rev-parse", "--verify", "-q", "refs/heads/main"])
            .current_dir(&mirror)
            .output()
            .expect("git");
        assert!(pushed.status.success());
        assert_eq!(
            Some(String::from_utf8_lossy(&pushed.stdout).trim().to_owned()),
            store.head()
        );
    }

    #[test]
    fn a_non_unique_old_string_is_refused_without_a_commit() {
        let dir = tempfile::tempdir().expect("dir");
        let (server, store) = server(dir.path());
        call(
            &server,
            "memory",
            json!({"command": "create", "reason": "add", "file_path": "notes/release.md", "description": "Releases", "file_text": "tag tag"}),
        );
        let before = commits(&store);
        let result = call(
            &server,
            "memory",
            json!({"command": "str_replace", "reason": "edit", "file_path": "notes/release.md", "old_string": "tag", "new_string": "label"}),
        );
        assert_eq!(result["isError"], true);
        assert_eq!(commits(&store), before);
    }

    #[test]
    fn unknown_fields_are_refused() {
        let dir = tempfile::tempdir().expect("dir");
        let (server, store) = server(dir.path());
        let before = commits(&store);
        let result = call(
            &server,
            "memory",
            json!({"command": "delete", "reason": "x", "file_path": "notes/a.md", "colour": "red"}),
        );
        assert_eq!(result["isError"], true);
        assert!(
            result["content"][0]["text"]
                .as_str()
                .expect("text")
                .contains("colour")
        );
        assert_eq!(commits(&store), before);
    }

    #[test]
    fn insert_rename_and_update_description_each_commit_once() {
        let dir = tempfile::tempdir().expect("dir");
        let (server, store) = server(dir.path());
        call(
            &server,
            "memory",
            json!({"command": "create", "reason": "add", "file_path": "notes/release.md", "description": "Releases", "file_text": "first\nthird\n"}),
        );
        let result = call(
            &server,
            "memory",
            json!({"command": "insert", "reason": "insert", "file_path": "notes/release.md", "insert_line": 1, "insert_text": "second"}),
        );
        assert!(result.get("isError").is_none(), "{result}");
        let text = store.committed_text("notes/release.md").expect("committed");
        assert!(text.ends_with("first\nsecond\nthird\n"), "{text}");

        let result = call(
            &server,
            "memory",
            json!({"command": "update_description", "reason": "describe", "file_path": "notes/release.md", "description": "How releases are cut"}),
        );
        assert!(result.get("isError").is_none(), "{result}");
        assert!(
            store
                .committed_text("notes/release.md")
                .expect("committed")
                .contains("description: How releases are cut")
        );

        let before = commits(&store);
        let result = call(
            &server,
            "memory",
            json!({"command": "rename", "reason": "move", "old_path": "notes/release.md", "new_path": "reference/release.md"}),
        );
        assert!(result.get("isError").is_none(), "{result}");
        assert_eq!(commits(&store), before + 1);
        assert!(store.committed_text("notes/release.md").is_none());
        assert!(store.committed_text("reference/release.md").is_some());
    }

    #[test]
    fn apply_patch_takes_input_and_reason() {
        let dir = tempfile::tempdir().expect("dir");
        let (server, store) = server(dir.path());
        let before = commits(&store);
        let patch = "*** Begin Patch\n*** Add File: notes/deploy.md\n+---\n+description: Deploy steps\n+---\n+Run the script.\n*** End Patch";
        let result = call(
            &server,
            "memory_apply_patch",
            json!({"input": patch, "reason": "record deploy steps"}),
        );
        assert!(result.get("isError").is_none(), "{result}");
        assert_eq!(commits(&store), before + 1);
        let missing = call(&server, "memory_apply_patch", json!({"input": patch}));
        assert_eq!(missing["isError"], true);
    }

    #[test]
    fn without_a_store_every_call_names_the_reason() {
        let server = LegacyServer::new(Err("git is not available".to_owned())).expect("server");
        let result = call(&server, "memory_search", json!({"query": "x"}));
        assert_eq!(result["isError"], true);
        assert_eq!(result["content"][0]["text"], "git is not available");
    }

    #[test]
    fn identity_arguments_parse() {
        assert_eq!(parse_args(&[]), Ok(None));
        assert_eq!(
            parse_args(&["--identity".to_owned(), "proj-1".to_owned()]),
            Ok(Some("proj-1".to_owned()))
        );
        assert!(parse_args(&["--bank".to_owned()]).is_err());
    }
}
