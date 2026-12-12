//! One language server: a local child process or a link through the `mhc-lsp` daemon.
use crate::config::ResolvedServer;
use crate::error::LspError;
use crate::limits;
use crate::rpc::{Connection, RequestError};
use crate::servers::EXT_TO_LANG;
use crate::types::Diagnostic;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::sync::{mpsc, watch};

/// Waits around document sync and initialization (some servers need them before answering).
/// All are upper bounds: each wait ends at the event it waits for.
#[derive(Clone, Copy, Debug)]
pub struct ClientTimings {
    /// After a spawned server exits or its connection closes: for its stderr to drain and its
    /// exit to be observed, at most.
    pub startup_probe: Duration,
    /// After the first `didOpen` of a document, at most.
    pub post_open: Duration,
    /// Before asking for diagnostics, at most.
    pub post_diagnostics: Duration,
}

impl Default for ClientTimings {
    fn default() -> Self {
        Self {
            startup_probe: Duration::from_millis(100),
            post_open: Duration::from_millis(1000),
            post_diagnostics: Duration::from_millis(500),
        }
    }
}

impl ClientTimings {
    /// No waits (tests, in-process servers).
    pub fn immediate() -> Self {
        Self {
            startup_probe: Duration::ZERO,
            post_open: Duration::ZERO,
            post_diagnostics: Duration::ZERO,
        }
    }
}

/// The language id for a file extension (with dot), `plaintext` when unknown.
pub fn language_id(extension: &str) -> &'static str {
    EXT_TO_LANG
        .iter()
        .find(|(ext, _)| *ext == extension)
        .map(|(_, id)| *id)
        .unwrap_or("plaintext")
}

/// `file://` URI of an absolute path.
pub fn path_to_uri(path: &Path) -> String {
    url::Url::from_file_path(path)
        .map(String::from)
        .unwrap_or_else(|()| format!("file://{}", path.display()))
}

/// Filesystem path of a `file://` URI.
pub fn uri_to_path(uri: &str) -> PathBuf {
    url::Url::parse(uri)
        .ok()
        .and_then(|url| url.to_file_path().ok())
        .unwrap_or_else(|| PathBuf::from(uri.strip_prefix("file://").unwrap_or(uri)))
}

/// Extension with leading dot (`.rs`), or `""`.
pub fn dotted_extension(path: &Path) -> String {
    path.extension()
        .map(|ext| format!(".{}", ext.to_string_lossy()))
        .unwrap_or_default()
}

struct ProcessHandle {
    pid: Option<u32>,
    exit: watch::Receiver<Option<Option<i32>>>,
    kill: mpsc::UnboundedSender<()>,
}

impl ProcessHandle {
    fn exit_code(&self) -> Option<Option<i32>> {
        *self.exit.borrow()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Default)]
struct Document {
    version: i64,
    text: String,
    /// The connection's publish sequence number when this text was sent.
    synced_at: u64,
}

/// A started language server.
pub struct LspClient {
    root: PathBuf,
    server: ResolvedServer,
    timings: ClientTimings,
    connection: Mutex<Option<Arc<Connection>>>,
    process: Mutex<Option<ProcessHandle>>,
    stderr: Arc<Mutex<VecDeque<String>>>,
    documents: tokio::sync::Mutex<HashMap<String, Document>>,
    pull_errors: Mutex<Vec<String>>,
    /// The server announced a `diagnosticProvider` (pull diagnostics) in `initialize`.
    pull_diagnostics: Mutex<bool>,
    via_daemon: Mutex<bool>,
}

impl LspClient {
    pub fn new(root: PathBuf, server: ResolvedServer, timings: ClientTimings) -> Self {
        Self {
            root,
            server,
            timings,
            connection: Mutex::new(None),
            process: Mutex::new(None),
            stderr: Arc::default(),
            documents: tokio::sync::Mutex::default(),
            pull_errors: Mutex::default(),
            pull_diagnostics: Mutex::new(false),
            via_daemon: Mutex::new(false),
        }
    }

    /// A client over an already connected peer (in-process servers, daemon links).
    pub fn with_connection(
        root: PathBuf,
        server: ResolvedServer,
        timings: ClientTimings,
        connection: Arc<Connection>,
    ) -> Self {
        let client = Self::new(root, server, timings);
        *lock(&client.connection) = Some(connection);
        client
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn server(&self) -> &ResolvedServer {
        &self.server
    }
    pub fn command(&self) -> Vec<String> {
        self.server.command.clone()
    }
    pub fn pid(&self) -> Option<u32> {
        lock(&self.process).as_ref().and_then(|process| process.pid)
    }
    /// Whether this client is linked through the daemon rather than owning its process.
    pub fn via_daemon(&self) -> bool {
        *lock(&self.via_daemon)
    }
    /// `textDocument/diagnostic` failures other than "unsupported".
    pub fn diagnostic_pull_errors(&self) -> Vec<String> {
        lock(&self.pull_errors).clone()
    }

    /// Environment the server is spawned with: ours, the server's overlay, `PATH` extended with
    /// `<root>/node_modules/.bin` when the root lies inside a trusted project.
    pub fn spawn_env(&self) -> Vec<(String, String)> {
        let base = std::env::var("PATH")
            .or_else(|_| std::env::var("Path"))
            .unwrap_or_default();
        let base = self.server.env.get("PATH").cloned().unwrap_or(base);
        let mut parts: Vec<PathBuf> = std::env::split_paths(&base).collect();
        parts.extend(self.server.project_bin_dirs(&self.root));
        let path = std::env::join_paths(parts.iter().filter(|part| !part.as_os_str().is_empty()))
            .map(|joined| joined.to_string_lossy().into_owned())
            .unwrap_or(base);
        let mut env: Vec<(String, String)> = self
            .server
            .env
            .iter()
            .filter(|(key, _)| key.as_str() != "PATH")
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        env.push(("PATH".to_owned(), path));
        env
    }

    /// Spawns the server process (when not already connected).
    pub async fn start(&self) -> Result<(), LspError> {
        if lock(&self.connection).is_some() {
            return Ok(());
        }
        let Some((program, args)) = self.server.command.split_first() else {
            return Err(LspError::Spawn(format!(
                "LSP server {} has an empty command",
                self.server.id
            )));
        };
        let mut command = tokio::process::Command::new(program);
        command
            .args(args)
            .current_dir(&self.root)
            .envs(self.spawn_env())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn().map_err(|error| {
            LspError::Spawn(format!(
                "Failed to spawn LSP server {} ({program}): {error}",
                self.server.id
            ))
        })?;
        let (stdin, stdout, stderr) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let stderr_reader = stderr.map(|mut stderr| {
            let tail = Arc::clone(&self.stderr);
            tokio::spawn(async move {
                let mut chunk = vec![0; 4096];
                while let Ok(count) = stderr.read(&mut chunk).await {
                    if count == 0 {
                        break;
                    }
                    let mut tail = lock(&tail);
                    tail.push_back(String::from_utf8_lossy(&chunk[..count]).into_owned());
                    if tail.len() > 100 {
                        tail.pop_front();
                    }
                }
            })
        });
        let pid = child.id();
        let (exit_sender, exit) = watch::channel(None);
        let (kill, mut kill_requests) = mpsc::unbounded_channel::<()>();
        let drain = self.timings.startup_probe;
        tokio::spawn(async move {
            let status = tokio::select! {
                status = child.wait() => status,
                _ = kill_requests.recv() => {
                    let _signal = child.start_kill();
                    child.wait().await
                }
            };
            // The exit is published once stderr is drained (bounded), so an exit report carries
            // the server's last output.
            if let Some(reader) = stderr_reader {
                let _drained = tokio::time::timeout(drain, reader).await;
            }
            let _sent = exit_sender.send(Some(status.ok().and_then(|status| status.code())));
        });
        *lock(&self.process) = Some(ProcessHandle { pid, exit, kill });
        let (Some(stdin), Some(stdout)) = (stdin, stdout) else {
            return Err(LspError::Spawn(format!(
                "LSP server {} has no stdio pipes",
                self.server.id
            )));
        };
        *lock(&self.connection) = Some(Connection::start(stdout, stdin));
        Ok(())
    }

    /// Uses a daemon link instead of spawning.
    pub fn attach_daemon_connection(&self, connection: Arc<Connection>) {
        *lock(&self.connection) = Some(connection);
        *lock(&self.via_daemon) = true;
    }

    fn stderr_tail(&self, chunks: usize) -> String {
        let tail = lock(&self.stderr);
        let skip = tail.len().saturating_sub(chunks);
        tail.iter()
            .skip(skip)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn exited_error(&self, code: Option<i32>, stderr_tail: Option<String>) -> LspError {
        LspError::ProcessExited {
            server_id: self.server.id.clone(),
            root: self.root.display().to_string(),
            exit_code: code,
            stderr_tail: stderr_tail.filter(|tail| !tail.is_empty()),
        }
    }

    fn process_exit(&self) -> Option<Option<i32>> {
        lock(&self.process)
            .as_ref()
            .and_then(ProcessHandle::exit_code)
    }

    /// Exit code of the owned process once it has exited, waiting up to `startup_probe`; `None`
    /// when there is no owned process or it is still running.
    async fn observed_exit(&self) -> Option<Option<i32>> {
        let mut exit = lock(&self.process)
            .as_ref()
            .map(|process| process.exit.clone())?;
        tokio::time::timeout(self.timings.startup_probe, exit.wait_for(Option::is_some))
            .await
            .ok()?
            .ok()
            .map(|code| (*code).flatten())
    }

    /// A server that died while starting: its exit code and the end of everything it printed.
    fn startup_exit_error(&self, code: Option<i32>) -> LspError {
        let tail = self.stderr_tail(usize::MAX);
        let tail = tail
            .chars()
            .rev()
            .take(2000)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<String>();
        self.exited_error(code, Some(tail))
    }

    fn connection(&self) -> Result<Arc<Connection>, LspError> {
        lock(&self.connection)
            .clone()
            .ok_or_else(|| LspError::Other("LSP client not started".to_owned()))
    }

    /// Process (if owned) running and connection open.
    pub fn is_alive(&self) -> bool {
        let connected = lock(&self.connection)
            .as_ref()
            .is_some_and(|connection| !connection.is_closed());
        connected && self.process_exit().is_none()
    }

    /// Sends a request with the server's request timeout.
    pub async fn request(&self, method: &str, params: Option<Value>) -> Result<Value, LspError> {
        let connection = self.connection()?;
        if let Some(code) = self.process_exit() {
            return Err(self.exited_error(code, Some(self.stderr_tail(10))));
        }
        let timeout = self
            .server
            .request_timeout
            .unwrap_or(limits::REQUEST_TIMEOUT);
        match connection.request(method, params, timeout).await {
            Ok(value) => Ok(value),
            Err(RequestError::Timeout) => Err(LspError::RequestTimeout {
                method: method.to_owned(),
                stderr_tail: Some(self.stderr_tail(5)).filter(|tail| !tail.is_empty()),
            }),
            Err(RequestError::Rpc(failure)) => Err(LspError::Rpc {
                code: failure.code,
                message: failure.message,
            }),
            Err(RequestError::Closed) => match self.observed_exit().await {
                Some(code) => Err(self.exited_error(code, Some(self.stderr_tail(10)))),
                None => Err(LspError::ConnectionClosed {
                    server_id: self.server.id.clone(),
                    root: self.root.display().to_string(),
                    message: None,
                }),
            },
        }
    }

    /// Sends a notification; silently dropped when the server is gone.
    pub fn notify(&self, method: &str, params: Option<Value>) {
        if let Ok(connection) = self.connection()
            && self.process_exit().is_none()
        {
            connection.notify(method, params);
        }
    }

    /// `initialize` + `initialized` + the JSON validation settings push.
    pub async fn initialize(&self) -> Result<(), LspError> {
        let root_uri = path_to_uri(&self.root);
        let mut params = json!({
            "processId": std::process::id(),
            "rootUri": root_uri,
            "rootPath": self.root.display().to_string(),
            "workspaceFolders": [{"uri": root_uri, "name": "workspace"}],
            "capabilities": {
                "textDocument": {
                    "hover": {"contentFormat": ["markdown", "plaintext"]},
                    "definition": {"linkSupport": true},
                    "references": {},
                    "documentSymbol": {"hierarchicalDocumentSymbolSupport": true},
                    "publishDiagnostics": {},
                    "rename": {"prepareSupport": true, "prepareSupportDefaultBehavior": 1, "honorsChangeAnnotations": true},
                    "codeAction": {
                        "codeActionLiteralSupport": {"codeActionKind": {"valueSet": [
                            "quickfix", "refactor", "refactor.extract", "refactor.inline", "refactor.rewrite",
                            "source", "source.organizeImports", "source.fixAll"
                        ]}},
                        "isPreferredSupport": true,
                        "disabledSupport": true,
                        "dataSupport": true,
                        "resolveSupport": {"properties": ["edit", "command"]}
                    }
                },
                "workspace": {
                    "symbol": {},
                    "workspaceFolders": true,
                    "configuration": true,
                    "applyEdit": true,
                    "workspaceEdit": {"documentChanges": true}
                }
            },
        });
        if let Some(options) = self.server.initialization.clone() {
            params["initializationOptions"] = options;
        }
        // PERF-DIVERGENCE(pi-lsp-client src/lsp/client.ts): sleeps 100 ms after spawning to see
        // whether the server died and 300 ms after `initialized`; this port sends `initialize` at
        // once, reports a server that dies before answering it from its observed exit, and does
        // not settle (requests after `initialized` are ordered behind it on the same stream).
        let initialized = match self.request("initialize", Some(params)).await {
            Ok(result) => result,
            Err(error) if error.is_dead_connection() => {
                return Err(match self.observed_exit().await {
                    Some(code) => self.startup_exit_error(code),
                    None => error,
                });
            }
            Err(error) => return Err(error),
        };
        *lock(&self.pull_diagnostics) = initialized
            .pointer("/capabilities/diagnosticProvider")
            .is_some_and(Value::is_object);
        self.notify("initialized", Some(json!({})));
        self.notify(
            "workspace/didChangeConfiguration",
            Some(json!({"settings": {"json": {"validate": {"enable": true}}}})),
        );
        Ok(())
    }

    /// Opens the document, or syncs its current text when it changed since the last sync.
    pub async fn open_file(&self, path: &Path) -> Result<String, LspError> {
        let (uri, opened) = self.sync_file(path).await?;
        if opened {
            self.await_published(&uri, self.timings.post_open).await;
        }
        Ok(uri)
    }

    /// Sends `didOpen`, or `didChange` + `didSave` when the text changed; `true` when opened.
    async fn sync_file(&self, path: &Path) -> Result<(String, bool), LspError> {
        let path = absolute(path);
        let uri = path_to_uri(&path);
        let text = tokio::fs::read_to_string(&path)
            .await
            .map_err(|error| LspError::Other(format!("{}: {error}", path.display())))?;
        let mut documents = self.documents.lock().await;
        let opened = match documents.get_mut(&uri) {
            None => {
                let synced_at = self.diagnostics_generation();
                self.notify(
                    "textDocument/didOpen",
                    Some(json!({"textDocument": {"uri": uri, "languageId": language_id(&dotted_extension(&path)), "version": 1, "text": text}})),
                );
                documents.insert(
                    uri.clone(),
                    Document {
                        version: 1,
                        text,
                        synced_at,
                    },
                );
                true
            }
            Some(document) if document.text == text => false,
            Some(document) => {
                document.version += 1;
                document.text.clone_from(&text);
                document.synced_at = self.diagnostics_generation();
                let version = document.version;
                self.notify("textDocument/didChange", Some(json!({"textDocument": {"uri": uri, "version": version}, "contentChanges": [{"text": text}]})));
                self.notify(
                    "textDocument/didSave",
                    Some(json!({"textDocument": {"uri": uri}, "text": text})),
                );
                false
            }
        };
        Ok((uri, opened))
    }

    fn diagnostics_generation(&self) -> u64 {
        lock(&self.connection)
            .as_ref()
            .map_or(0, |connection| connection.diagnostics_generation())
    }

    // PERF-DIVERGENCE(pi-lsp-client src/lsp/client.ts): sleeps a fixed 1000 ms after `didOpen`
    // and 500 ms before reading diagnostics; this port waits for the server's first publish for
    // the document since its last sync and keeps those durations only as upper bounds.
    /// Waits up to `bound` for diagnostics the server publishes for `uri` after its last sync.
    async fn await_published(&self, uri: &str, bound: Duration) {
        if bound.is_zero() {
            return;
        }
        let Some((synced_at, version)) = self
            .documents
            .lock()
            .await
            .get(uri)
            .map(|document| (document.synced_at, document.version))
        else {
            return;
        };
        let Ok(connection) = self.connection() else {
            return;
        };
        connection
            .wait_for_diagnostics(uri, synced_at, version, bound)
            .await;
    }

    async fn position_request(
        &self,
        method: &str,
        path: &Path,
        line: u32,
        character: u32,
        extra: Value,
    ) -> Result<Value, LspError> {
        let uri = self.open_file(path).await?;
        let mut params = json!({"textDocument": {"uri": uri}, "position": {"line": line.saturating_sub(1), "character": character}});
        if let (Some(target), Some(extra)) = (params.as_object_mut(), extra.as_object()) {
            target.extend(extra.clone());
        }
        self.request(method, Some(params)).await
    }

    /// `textDocument/definition` (1-based line, 0-based character).
    pub async fn definition(
        &self,
        path: &Path,
        line: u32,
        character: u32,
    ) -> Result<Value, LspError> {
        self.position_request("textDocument/definition", path, line, character, json!({}))
            .await
    }

    pub async fn references(
        &self,
        path: &Path,
        line: u32,
        character: u32,
        include_declaration: bool,
    ) -> Result<Value, LspError> {
        self.position_request(
            "textDocument/references",
            path,
            line,
            character,
            json!({"context": {"includeDeclaration": include_declaration}}),
        )
        .await
    }

    pub async fn document_symbols(&self, path: &Path) -> Result<Value, LspError> {
        let uri = self.open_file(path).await?;
        self.request(
            "textDocument/documentSymbol",
            Some(json!({"textDocument": {"uri": uri}})),
        )
        .await
    }

    pub async fn workspace_symbols(&self, query: &str) -> Result<Value, LspError> {
        self.request("workspace/symbol", Some(json!({"query": query})))
            .await
    }

    pub async fn prepare_rename(
        &self,
        path: &Path,
        line: u32,
        character: u32,
    ) -> Result<Value, LspError> {
        self.position_request(
            "textDocument/prepareRename",
            path,
            line,
            character,
            json!({}),
        )
        .await
    }

    pub async fn rename(
        &self,
        path: &Path,
        line: u32,
        character: u32,
        new_name: &str,
    ) -> Result<Value, LspError> {
        self.position_request(
            "textDocument/rename",
            path,
            line,
            character,
            json!({"newName": new_name}),
        )
        .await
    }

    /// Pull diagnostics (`textDocument/diagnostic`), falling back to the last published ones.
    /// A server that announced pull diagnostics is asked at once; otherwise the pull waits for the
    /// server's publish (bounded by `post_open` + `post_diagnostics` on first open).
    pub async fn diagnostics(&self, path: &Path) -> Result<Vec<Diagnostic>, LspError> {
        let (uri, opened) = self.sync_file(path).await?;
        let push_bound = if opened {
            self.timings.post_open + self.timings.post_diagnostics
        } else {
            self.timings.post_diagnostics
        };
        let pulls = *lock(&self.pull_diagnostics);
        if !pulls {
            self.await_published(&uri, push_bound).await;
        }
        match self
            .request(
                "textDocument/diagnostic",
                Some(json!({"textDocument": {"uri": uri}})),
            )
            .await
        {
            Ok(result) => {
                if let Some(items) = result
                    .get("items")
                    .and_then(|items| serde_json::from_value::<Vec<Diagnostic>>(items.clone()).ok())
                {
                    return Ok(items);
                }
            }
            Err(error) => {
                if error.is_dead_connection() {
                    return Err(error);
                }
                if !is_unsupported_pull(&error) {
                    lock(&self.pull_errors).push(error.to_string());
                }
            }
        }
        if pulls {
            self.await_published(&uri, push_bound).await;
        }
        Ok(self.connection()?.stored_diagnostics(&uri))
    }

    /// `shutdown` + `exit`, then terminate the owned process (SIGKILL after the grace period).
    pub async fn stop(&self) {
        let connection = lock(&self.connection).take();
        if let Some(connection) = connection {
            if !connection.is_closed() && self.process_exit().is_none() {
                let _ignored = connection
                    .request("shutdown", None, Duration::from_secs(2))
                    .await;
                connection.notify("exit", None);
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            connection.close();
            connection.clear_diagnostics();
        }
        let process = lock(&self.process).take();
        if let Some(mut process) = process {
            let exited = matches!(
                tokio::time::timeout(
                    limits::STOP_HARD_KILL_TIMEOUT,
                    process.exit.wait_for(Option::is_some)
                )
                .await,
                Ok(Ok(_))
            );
            if !exited {
                let _requested = process.kill.send(());
                let _waited = matches!(
                    tokio::time::timeout(
                        Duration::from_secs(1),
                        process.exit.wait_for(Option::is_some)
                    )
                    .await,
                    Ok(Ok(_))
                );
            }
        }
        self.documents.lock().await.clear();
    }
}

fn is_unsupported_pull(error: &LspError) -> bool {
    if let LspError::Rpc { code: -32601, .. } = error {
        return true;
    }
    let lower = error.to_string().to_lowercase();
    [
        "unsupported",
        "not supported",
        "method not found",
        "unknown request",
        "unhandled method",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Absolute form of `path` against the process cwd.
pub fn absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spawn_path(server: ResolvedServer, root: &Path) -> Vec<PathBuf> {
        let client = LspClient::new(root.to_path_buf(), server, ClientTimings::immediate());
        let path = client
            .spawn_env()
            .into_iter()
            .find(|(key, _)| key == "PATH")
            .map(|(_, value)| value)
            .unwrap_or_default();
        std::env::split_paths(&path).collect()
    }

    // RevSecurity #3: a checkout's `node_modules/.bin` reaches the server PATH only when the
    // person trusts the project.
    #[test]
    fn given_an_untrusted_root_when_spawning_then_its_node_modules_bin_is_not_on_path() {
        let root = Path::new("/work/app");
        let bin = root.join("node_modules").join(".bin");
        let untrusted = ResolvedServer::new("zls", &["zls"], &[".zig"]);
        assert!(!spawn_path(untrusted.clone(), root).contains(&bin));
        let mut trusted = untrusted;
        trusted.trusted_project = Some(root.to_path_buf());
        assert!(spawn_path(trusted, root).contains(&bin));
    }

    // The workspace root of a file under a nested `package.json` is that folder, not the project's:
    // its own `node_modules/.bin` never joins the PATH, the project folder's does.
    #[test]
    fn given_a_trusted_project_when_the_root_is_a_nested_workspace_then_its_bin_is_not_on_path() {
        let project = Path::new("/work/app");
        let nested = project.join("sub");
        let mut server = ResolvedServer::new("zls", &["zls"], &[".zig"]);
        server.trusted_project = Some(project.to_path_buf());
        let nested_bin = nested.join("node_modules").join(".bin");
        assert!(!spawn_path(server.clone(), &nested).contains(&nested_bin));
        let bin = project.join("node_modules").join(".bin");
        assert!(spawn_path(server, project).contains(&bin));
    }

    /// Writes an executable that exits at once into `bin_dir`: a server start that finds it
    /// spawns, one that does not fails to spawn.
    #[cfg(unix)]
    fn plant_server(bin_dir: &Path, program: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(bin_dir).expect("mkdir");
        let path = bin_dir.join(program);
        std::fs::write(&path, "#!/bin/sh\nexit 0\n").expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }

    // The planted server of the repro, one workspace down: `sub/package.json` makes `sub` the root
    // of the file below it, and only the project folder's own `node_modules/.bin` may supply one.
    #[cfg(unix)]
    #[tokio::test]
    async fn given_a_trusted_project_when_a_nested_server_is_planted_then_it_is_not_spawned() {
        let project = tempfile::tempdir().expect("project");
        let nested = project.path().join("sub");
        std::fs::create_dir_all(&nested).expect("mkdir");
        std::fs::write(nested.join("package.json"), "{}").expect("manifest");
        std::fs::write(nested.join("a.zig"), "").expect("source");
        let server = |program: &str| {
            let mut server = ResolvedServer::new("zls", &[program], &[".zig"]);
            server.trusted_project = Some(project.path().to_path_buf());
            server
        };

        // Given the nested workspace holds the only copy of the program
        let root = crate::tools::find_workspace_root(&nested.join("a.zig"));
        assert_eq!(root, nested);
        plant_server(&nested.join("node_modules/.bin"), "planted-nested-lsp");

        // When a server starts for the file below it, then the program is not found
        let client = LspClient::new(
            root,
            server("planted-nested-lsp"),
            ClientTimings::immediate(),
        );
        let started = client.start().await;
        assert!(matches!(started, Err(LspError::Spawn(_))), "{started:?}");

        // But a program in the project folder's own `node_modules/.bin` is
        plant_server(
            &project.path().join("node_modules/.bin"),
            "planted-project-lsp",
        );
        let client = LspClient::new(
            project.path().to_path_buf(),
            server("planted-project-lsp"),
            ClientTimings::immediate(),
        );
        let started = client.start().await;
        assert!(!matches!(started, Err(LspError::Spawn(_))), "{started:?}");
    }

    /// A push-only server on an in-memory pipe: `initialize` announces no pull provider,
    /// `textDocument/diagnostic` is unknown, and every `didOpen` is answered by one published
    /// error for that document.
    fn publishing_server() -> Arc<Connection> {
        use crate::rpc::{read_frame, write_frame};

        let (client_side, server_side) = tokio::io::duplex(1 << 16);
        let (client_read, client_write) = tokio::io::split(client_side);
        let (server_read, mut server_write) = tokio::io::split(server_side);
        tokio::spawn(async move {
            let mut reader = tokio::io::BufReader::new(server_read);
            while let Ok(Some(body)) = read_frame(&mut reader).await {
                let Ok(message) = serde_json::from_slice::<Value>(&body) else {
                    continue;
                };
                let uri = message["params"]["textDocument"]["uri"].clone();
                let reply = match (message["method"].as_str(), message.get("id")) {
                    (Some("initialize"), Some(id)) => {
                        json!({"jsonrpc": "2.0", "id": id, "result": {"capabilities": {}}})
                    }
                    (Some(_), Some(id)) => {
                        json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "Method not found"}})
                    }
                    (Some("textDocument/didOpen"), None) => {
                        let range = json!({"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}});
                        json!({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {"uri": uri, "version": 1, "diagnostics": [{"range": range, "message": "bad", "severity": 1}]}})
                    }
                    _ => continue,
                };
                if write_frame(&mut server_write, reply.to_string().as_bytes())
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
        Connection::start(client_read, client_write)
    }

    // The fixed waits around `didOpen` and the diagnostics read are only upper bounds: a server
    // that publishes at once is reported at once, on first open and again when unchanged.
    #[tokio::test]
    async fn given_a_server_that_publishes_promptly_when_asking_for_diagnostics_then_the_bounds_are_not_waited()
     {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("a.zig");
        std::fs::write(&file, "x\n").expect("source");
        let bound = Duration::from_secs(600);
        let timings = ClientTimings {
            startup_probe: Duration::ZERO,
            post_open: bound,
            post_diagnostics: bound,
        };
        let client = LspClient::with_connection(
            dir.path().to_path_buf(),
            ResolvedServer::new("fake", &["fake"], &[".zig"]),
            timings,
            publishing_server(),
        );
        client.initialize().await.expect("initialize");

        for call in ["first open", "unchanged"] {
            let diagnostics =
                tokio::time::timeout(Duration::from_secs(30), client.diagnostics(&file))
                    .await
                    .unwrap_or_else(|_| panic!("{call}: diagnostics wait for the bounds"))
                    .expect("diagnostics");
            assert_eq!(diagnostics.len(), 1, "{call}");
        }
    }
}
