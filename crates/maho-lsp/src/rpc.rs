//! Content-Length framed JSON-RPC 2.0 over an async byte stream (LSP base protocol).
use crate::client::{path_to_uri, uri_to_path};
use crate::types::Diagnostic;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot, watch};

/// Largest accepted frame body.
pub const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;

/// Reads one frame body. `Ok(None)` at a clean end of stream.
pub async fn read_frame<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
) -> std::io::Result<Option<Vec<u8>>> {
    let mut length: Option<usize> = None;
    let mut saw_header = false;
    let mut remaining = 8192_u64;
    loop {
        let mut line = String::new();
        let read = (&mut *reader)
            .take(remaining + 1)
            .read_line(&mut line)
            .await?;
        remaining = remaining.checked_sub(read as u64).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "frame headers too large")
        })?;
        if read == 0 {
            return if saw_header {
                Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "stream ended inside a frame header",
                ))
            } else {
                Ok(None)
            };
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            if !saw_header {
                continue;
            }
            break;
        }
        saw_header = true;
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().ok();
        }
    }
    let length = length.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "frame without Content-Length",
        )
    })?;
    if length > MAX_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).await?;
    Ok(Some(body))
}

/// Header + body for one message.
pub fn encode_frame(body: &[u8]) -> Vec<u8> {
    let mut frame = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    frame.extend_from_slice(body);
    frame
}

/// Writes one frame and flushes.
pub async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    body: &[u8],
) -> std::io::Result<()> {
    writer.write_all(&encode_frame(body)).await?;
    writer.flush().await
}

/// JSON-RPC error object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RpcFailure {
    pub code: i64,
    pub message: String,
}

/// Why a request produced no result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RequestError {
    Rpc(RpcFailure),
    Closed,
    Timeout,
}

/// The key diagnostics for `uri` are stored under. Servers may encode a file URI differently from
/// [`path_to_uri`] (`%5Bid%5D.tsx`, `c%3A`), so file URIs are rebuilt from the path they name; on
/// Windows the drive letter is lowercased too. Other URIs are kept.
fn diagnostics_key(uri: &str, windows: bool) -> String {
    const DRIVE: usize = "file:///".len();
    if !uri.starts_with("file:") {
        return uri.to_owned();
    }
    let mut key = path_to_uri(&uri_to_path(uri));
    if windows
        && key.as_bytes().get(DRIVE + 1) == Some(&b':')
        && let Some(drive) = key.get_mut(DRIVE..=DRIVE)
    {
        drive.make_ascii_lowercase();
    }
    key
}

type Pending = Arc<Mutex<HashMap<i64, oneshot::Sender<Result<Value, RpcFailure>>>>>;

/// Diagnostics a server published for one URI.
struct Published {
    /// Position of this publish in the connection's publish sequence (from 1).
    seq: u64,
    /// Document version the server tagged them with, when it did.
    version: Option<i64>,
    items: Vec<Diagnostic>,
}

/// A live JSON-RPC peer. Server-initiated requests get the minimal client answers; published
/// diagnostics are stored per document.
pub struct Connection {
    outgoing: mpsc::UnboundedSender<Vec<u8>>,
    pending: Pending,
    next_id: AtomicI64,
    closed: Arc<AtomicBool>,
    shutdown: Arc<tokio::sync::Notify>,
    closed_signal: Arc<tokio::sync::Notify>,
    /// By [`diagnostics_key`].
    diagnostics: Arc<Mutex<HashMap<String, Published>>>,
    /// Sequence number of the latest `publishDiagnostics`; bumped after it is stored.
    published: Arc<watch::Sender<u64>>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Connection {
    /// Starts reader and writer tasks on the current tokio runtime.
    pub fn start<R, W>(reader: R, writer: W) -> Arc<Self>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        Self::start_buffered(BufReader::new(reader), writer)
    }

    /// Like [`Connection::start`] for a reader that may already hold buffered bytes.
    pub fn start_buffered<R, W>(mut reader: BufReader<R>, mut writer: W) -> Arc<Self>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (outgoing, mut queue) = mpsc::unbounded_channel::<Vec<u8>>();
        let connection = Arc::new(Self {
            outgoing: outgoing.clone(),
            pending: Arc::default(),
            next_id: AtomicI64::new(1),
            closed: Arc::new(AtomicBool::new(false)),
            shutdown: Arc::new(tokio::sync::Notify::new()),
            closed_signal: Arc::new(tokio::sync::Notify::new()),
            diagnostics: Arc::default(),
            published: Arc::new(watch::Sender::new(0)),
        });
        let closed = Arc::clone(&connection.closed);
        let closed_signal = Arc::clone(&connection.closed_signal);
        let pending = Arc::clone(&connection.pending);
        let shutdown = Arc::clone(&connection.shutdown);
        tokio::spawn(async move {
            loop {
                let body = tokio::select! {
                    body = queue.recv() => body,
                    () = shutdown.notified() => None,
                };
                let Some(body) = body else { break };
                if write_frame(&mut writer, &body).await.is_err() {
                    break;
                }
            }
            let _flushed = writer.shutdown().await;
            drop(writer);
            closed.store(true, Ordering::SeqCst);
            closed_signal.notify_waiters();
            lock(&pending).clear();
        });
        let closed = Arc::clone(&connection.closed);
        let closed_signal = Arc::clone(&connection.closed_signal);
        let pending = Arc::clone(&connection.pending);
        let diagnostics = Arc::clone(&connection.diagnostics);
        let published = Arc::clone(&connection.published);
        let shutdown = Arc::clone(&connection.shutdown);
        tokio::spawn(async move {
            while let Ok(Some(body)) = read_frame(&mut reader).await {
                let Ok(message) = serde_json::from_slice::<Value>(&body) else {
                    continue;
                };
                dispatch(message, &pending, &diagnostics, &published, &outgoing);
            }
            shutdown.notify_one();
            closed.store(true, Ordering::SeqCst);
            closed_signal.notify_waiters();
            lock(&pending).clear();
        });
        connection
    }

    /// Stops writing (closing the write half) after already queued messages are flushed best-effort.
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.closed_signal.notify_waiters();
        self.shutdown.notify_one();
    }

    /// Resolves once the peer is closed. The flag is checked before parking so a close that already
    /// happened is never missed.
    pub async fn wait_closed(&self) {
        if self.is_closed() {
            return;
        }
        let notified = self.closed_signal.notified();
        if self.is_closed() {
            return;
        }
        notified.await;
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst) || self.outgoing.is_closed()
    }

    /// Sends a request and waits up to `timeout` for its response.
    pub async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, RequestError> {
        if self.is_closed() {
            return Err(RequestError::Closed);
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (sender, receiver) = oneshot::channel();
        lock(&self.pending).insert(id, sender);
        let mut message = json!({"jsonrpc": "2.0", "id": id, "method": method});
        if let Some(params) = params {
            message["params"] = params;
        }
        if self
            .outgoing
            .send(message.to_string().into_bytes())
            .is_err()
        {
            lock(&self.pending).remove(&id);
            return Err(RequestError::Closed);
        }
        match tokio::time::timeout(timeout, receiver).await {
            Ok(Ok(Ok(value))) => Ok(value),
            Ok(Ok(Err(failure))) => Err(RequestError::Rpc(failure)),
            Ok(Err(_)) => Err(RequestError::Closed),
            Err(_) => {
                lock(&self.pending).remove(&id);
                Err(RequestError::Timeout)
            }
        }
    }

    /// Sends a notification. Returns `false` when the connection is closed.
    pub fn notify(&self, method: &str, params: Option<Value>) -> bool {
        if self.is_closed() {
            return false;
        }
        let mut message = json!({"jsonrpc": "2.0", "method": method});
        if let Some(params) = params {
            message["params"] = params;
        }
        self.outgoing.send(message.to_string().into_bytes()).is_ok()
    }

    /// Last diagnostics the server published for `uri`.
    pub fn stored_diagnostics(&self, uri: &str) -> Vec<Diagnostic> {
        lock(&self.diagnostics)
            .get(&diagnostics_key(uri, cfg!(windows)))
            .map(|published| published.items.clone())
            .unwrap_or_default()
    }

    /// Sequence number of the latest `publishDiagnostics` (0 before the first).
    pub fn diagnostics_generation(&self) -> u64 {
        *self.published.borrow()
    }

    /// Waits until the server publishes diagnostics for `uri` after publish number `after`,
    /// skipping ones tagged with a document version older than `min_version`. Gives up after
    /// `timeout` or when the connection closes.
    pub async fn wait_for_diagnostics(
        &self,
        uri: &str,
        after: u64,
        min_version: i64,
        timeout: Duration,
    ) {
        let key = diagnostics_key(uri, cfg!(windows));
        // Subscribed before the first check, so a publish between check and park is not missed.
        let mut changes = self.published.subscribe();
        let arrived = async {
            loop {
                let fresh = lock(&self.diagnostics).get(&key).is_some_and(|published| {
                    published.seq > after
                        && published
                            .version
                            .is_none_or(|version| version >= min_version)
                });
                if fresh || changes.changed().await.is_err() {
                    return;
                }
            }
        };
        tokio::select! {
            _ = tokio::time::timeout(timeout, arrived) => {}
            () = self.wait_closed() => {}
        }
    }

    pub fn clear_diagnostics(&self) {
        lock(&self.diagnostics).clear();
    }
}

fn dispatch(
    message: Value,
    pending: &Pending,
    diagnostics: &Mutex<HashMap<String, Published>>,
    published: &watch::Sender<u64>,
    outgoing: &mpsc::UnboundedSender<Vec<u8>>,
) {
    let method = message.get("method").and_then(Value::as_str);
    let id = message.get("id").cloned().filter(|id| !id.is_null());
    match (method, id) {
        (None, Some(id)) => {
            let Some(id) = id.as_i64() else { return };
            let Some(sender) = lock(pending).remove(&id) else {
                return;
            };
            let outcome = match message.get("error") {
                Some(error) => Err(RpcFailure {
                    code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
                    message: error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                }),
                None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
            };
            let _delivered = sender.send(outcome);
        }
        (Some(method), Some(id)) => {
            let reply = match server_request_result(method, message.get("params")) {
                Some(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                None => {
                    json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("Unhandled method {method}")}})
                }
            };
            let _queued = outgoing.send(reply.to_string().into_bytes());
        }
        (Some("textDocument/publishDiagnostics"), None) => {
            let Some(params) = message.get("params") else {
                return;
            };
            let Some(uri) = params.get("uri").and_then(Value::as_str) else {
                return;
            };
            let items = params
                .get("diagnostics")
                .and_then(|value| serde_json::from_value::<Vec<Diagnostic>>(value.clone()).ok())
                .unwrap_or_default();
            let version = params.get("version").and_then(Value::as_i64);
            let seq = *published.borrow() + 1;
            lock(diagnostics).insert(
                diagnostics_key(uri, cfg!(windows)),
                Published {
                    seq,
                    version,
                    items,
                },
            );
            published.send_replace(seq);
        }
        _ => {}
    }
}

/// Answers for the server→client requests a minimal client supports; `None` = method not found.
pub fn server_request_result(method: &str, params: Option<&Value>) -> Option<Value> {
    match method {
        "workspace/configuration" => {
            let items = params
                .and_then(|params| params.get("items"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            Some(Value::Array(
                items
                    .iter()
                    .map(|item| {
                        if item.get("section").and_then(Value::as_str) == Some("json") {
                            json!({"validate": {"enable": true}})
                        } else {
                            json!({})
                        }
                    })
                    .collect(),
            ))
        }
        "client/registerCapability"
        | "client/unregisterCapability"
        | "window/workDoneProgress/create" => Some(Value::Null),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frames_round_trip_and_tolerate_extra_headers() {
        let mut bytes =
            b"Content-Type: application/vscode-jsonrpc\r\nContent-Length: 2\r\n\r\n{}".to_vec();
        bytes.extend(encode_frame(b"[1]"));
        let mut reader = BufReader::new(bytes.as_slice());
        assert_eq!(
            read_frame(&mut reader).await.expect("frame 1"),
            Some(b"{}".to_vec())
        );
        assert_eq!(
            read_frame(&mut reader).await.expect("frame 2"),
            Some(b"[1]".to_vec())
        );
        assert_eq!(read_frame(&mut reader).await.expect("eof"), None);
    }

    #[tokio::test]
    async fn request_response_and_server_requests() {
        let (client_side, server_side) = tokio::io::duplex(1 << 16);
        let (client_read, client_write) = tokio::io::split(client_side);
        let connection = Connection::start(client_read, client_write);
        let (server_read, mut server_write) = tokio::io::split(server_side);
        let server = tokio::spawn(async move {
            let mut reader = BufReader::new(server_read);
            let request: Value = serde_json::from_slice(
                &read_frame(&mut reader).await.expect("read").expect("frame"),
            )
            .expect("json");
            let ask = json!({"jsonrpc":"2.0","id":"s1","method":"workspace/configuration","params":{"items":[{"section":"json"},{}]}});
            write_frame(&mut server_write, ask.to_string().as_bytes())
                .await
                .expect("ask");
            let answer: Value = serde_json::from_slice(
                &read_frame(&mut reader).await.expect("read").expect("frame"),
            )
            .expect("json");
            let publish = json!({"jsonrpc":"2.0","method":"textDocument/publishDiagnostics","params":{"uri":"file:///a","diagnostics":[{"range":{"start":{"line":0,"character":1},"end":{"line":0,"character":2}},"message":"m","severity":1}]}});
            write_frame(&mut server_write, publish.to_string().as_bytes())
                .await
                .expect("publish");
            let reply =
                json!({"jsonrpc":"2.0","id":request["id"],"result":{"echo":request["params"]}});
            write_frame(&mut server_write, reply.to_string().as_bytes())
                .await
                .expect("reply");
            answer
        });
        let result = connection
            .request("x/echo", Some(json!(5)), Duration::from_secs(5))
            .await
            .expect("result");
        assert_eq!(result, json!({"echo": 5}));
        let answer = server.await.expect("server");
        assert_eq!(answer["id"], "s1");
        assert_eq!(answer["result"], json!([{"validate":{"enable":true}}, {}]));
        assert_eq!(connection.stored_diagnostics("file:///a").len(), 1);
    }

    // M-67: only the encoding and the case of the drive letter are folded.
    #[test]
    fn diagnostics_key_folds_encoding_and_drive_letter() {
        let key = diagnostics_key("file:///C:/App/x.ts", true);
        assert_eq!(key, "file:///c:/App/x.ts");
        assert_eq!(diagnostics_key("file:///c%3A/App/x.ts", true), key);
        assert_ne!(diagnostics_key("file:///c:/app/x.ts", true), key);
        assert_eq!(
            diagnostics_key("file:///C:/App/x.ts", false),
            "file:///C:/App/x.ts"
        );
        for other in ["untitled:Untitled-1", "jdt://contents/a%5B.class"] {
            assert_eq!(diagnostics_key(other, true), other);
        }
    }

    // M-67: a server may percent-encode what `path_to_uri` does not.
    #[tokio::test]
    async fn given_a_server_that_encodes_brackets_when_waiting_then_its_diagnostics_are_found() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ours = path_to_uri(&dir.path().join("[id].tsx"));
        let theirs = ours.replace('[', "%5B").replace(']', "%5D");
        assert_ne!(ours, theirs);
        let (client_side, mut server_side) = tokio::io::duplex(1 << 16);
        let (read, write) = tokio::io::split(client_side);
        let connection = Connection::start(read, write);
        let publish = json!({"jsonrpc":"2.0","method":"textDocument/publishDiagnostics","params":{"uri":theirs,"diagnostics":[{"range":{"start":{"line":0,"character":1},"end":{"line":0,"character":2}},"message":"m","severity":1}]}});
        write_frame(&mut server_side, publish.to_string().as_bytes())
            .await
            .expect("publish");
        tokio::time::timeout(
            Duration::from_secs(30),
            connection.wait_for_diagnostics(&ours, 0, 1, Duration::from_secs(600)),
        )
        .await
        .expect("the publish ends the wait");
        assert_eq!(connection.stored_diagnostics(&ours).len(), 1);
    }

    #[tokio::test]
    async fn timeout_and_close() {
        let (client_side, server_side) = tokio::io::duplex(1024);
        let (read, write) = tokio::io::split(client_side);
        let connection = Connection::start(read, write);
        assert_eq!(
            connection
                .request("slow", None, Duration::from_millis(20))
                .await,
            Err(RequestError::Timeout)
        );
        drop(server_side);
        tokio::time::timeout(Duration::from_secs(1), connection.wait_closed())
            .await
            .expect("the connection reports its close");
        assert!(connection.is_closed());
        assert_eq!(
            connection.request("x", None, Duration::from_secs(1)).await,
            Err(RequestError::Closed)
        );
    }
}
