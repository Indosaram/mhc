use serde_json::Value;
use std::collections::{BTreeSet, VecDeque};
pub const MAX_PENDING_SESSION_EVENTS: usize = 512;
pub const MAX_PENDING_SESSION_EVENT_BYTES: usize = 1024 * 1024;
#[cfg(any(unix, windows))]
pub struct RpcSocketClient {
    stream: Option<RpcStream>,
    replies: VecDeque<Value>,
    pub frames: RpcClientFrames,
    reader: crate::jsonl::JsonlLineReader,
    lines: VecDeque<crate::jsonl::LineRecord>,
}
#[cfg(not(any(unix, windows)))]
pub struct RpcSocketClient {
    pub frames: RpcClientFrames,
}
#[cfg(unix)]
pub type RpcStream = tokio::net::UnixStream;
#[cfg(windows)]
pub type RpcStream = tokio::net::windows::named_pipe::NamedPipeClient;
#[cfg(not(any(unix, windows)))]
pub type RpcStream = ();
/// An authenticated connection to a Windows endpoint: the pipe name derives from the endpoint's secret and the
/// secret is sent before anything else. An endpoint whose secret cannot be read is an error, never a connection
/// without one.
#[cfg(windows)]
pub async fn connect_windows_pipe(
    path: &std::path::Path,
    secret_path: Option<&std::path::Path>,
) -> std::io::Result<RpcStream> {
    use crate::socket_transport::{
        SOCKET_HANDSHAKE_TIMEOUT_MS, read_socket_secret, resolve_socket_transport_address,
        send_socket_handshake, socket_secret_path,
    };
    use std::{io, path::PathBuf, time::Duration};

    let endpoint = path.to_str().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "invalid Windows RPC endpoint")
    })?;
    let secret_path = match secret_path {
        Some(path) => std::borrow::Cow::Borrowed(path),
        None => std::borrow::Cow::Owned(PathBuf::from(
            socket_secret_path(endpoint)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?,
        )),
    };
    // Windows uses the same secret-derived address and initial secret bytes as the
    // Windows status probe and upstream senpi, not the POSIX sealed endpoint protocol.
    let secret = read_socket_secret(&secret_path)?;
    let address = resolve_socket_transport_address(endpoint, "win32", Some(&secret))
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    let timeout = Duration::from_millis(SOCKET_HANDSHAKE_TIMEOUT_MS);
    let mut stream = crate::host_lifecycle::win32_pipe::connect(&address, timeout).await?;
    tokio::time::timeout(timeout, send_socket_handshake(&mut stream, &secret))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "RPC socket handshake timed out"))??;
    Ok(stream)
}

#[cfg(any(unix, windows))]
impl RpcSocketClient {
    #[cfg(unix)]
    pub async fn connect(path: &std::path::Path) -> std::io::Result<Self> {
        Ok(Self::from_stream(
            tokio::net::UnixStream::connect(path).await?,
        ))
    }
    #[cfg(windows)]
    pub async fn connect(path: &std::path::Path) -> std::io::Result<Self> {
        Ok(Self::from_stream(connect_windows_pipe(path, None).await?))
    }
    #[cfg(unix)]
    pub async fn connect_authenticated(
        path: &std::path::Path,
        secret_path: &std::path::Path,
    ) -> std::io::Result<Self> {
        let secret = crate::socket_transport::read_socket_secret(secret_path)?;
        let mut stream = tokio::net::UnixStream::connect(path).await?;
        crate::socket_transport::send_socket_handshake(&mut stream, &secret).await?;
        Ok(Self::from_stream(stream))
    }
    #[cfg(windows)]
    pub async fn connect_authenticated(
        path: &std::path::Path,
        secret_path: &std::path::Path,
    ) -> std::io::Result<Self> {
        Ok(Self::from_stream(
            connect_windows_pipe(path, Some(secret_path)).await?,
        ))
    }
    pub fn from_stream(stream: RpcStream) -> Self {
        Self {
            stream: Some(stream),
            replies: VecDeque::new(),
            frames: RpcClientFrames::for_socket(),
            reader: crate::jsonl::JsonlLineReader::default(),
            lines: VecDeque::new(),
        }
    }
    pub async fn prompt(
        &mut self,
        message: &str,
        options: Value,
        on_event: impl FnMut(Value),
        mut disposition: impl FnMut(&str),
        mut preflight: impl FnMut(bool),
    ) -> std::io::Result<()> {
        let mut command = options;
        command["type"] = "prompt".into();
        command["message"] = message.into();
        let response = self
            .request(command, true, on_event, |response| {
                if response["success"] == true {
                    disposition(
                        response["data"]["disposition"]
                            .as_str()
                            .unwrap_or("handled"),
                    );
                    preflight(true);
                } else {
                    preflight(false);
                }
            })
            .await;
        match response {
            Err(error) => {
                preflight(false);
                Err(error)
            }
            Ok(response) if response["success"] == true => Ok(()),
            Ok(response) => Err(std::io::Error::other(
                response["error"].as_str().unwrap_or_default(),
            )),
        }
    }
    pub async fn collect_events(
        &mut self,
        timeout: std::time::Duration,
    ) -> std::io::Result<Vec<Value>> {
        tokio::time::timeout(timeout, async {
            let mut events = Vec::new();
            loop {
                match self.receive_wire().await? {
                    Some(ClientFrame::Event(event)) => {
                        let settled = event["type"] == "agent_settled";
                        events.push(event);
                        if settled {
                            return Ok(events);
                        }
                    }
                    Some(ClientFrame::Response(reply)) => self.replies.push_back(reply),
                    Some(ClientFrame::Ignored) => {}
                    None => {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::BrokenPipe,
                            "RPC transport is gone",
                        ));
                    }
                }
            }
        })
        .await
        .map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "Timeout waiting for agent events. Stderr: ",
            )
        })?
    }
    pub async fn send(
        &mut self,
        command: Value,
        route: bool,
        expect_response: bool,
    ) -> std::io::Result<Value> {
        use tokio::io::AsyncWriteExt;
        let stream = self.stream.as_mut().ok_or_else(transport_gone)?;
        let command = self.frames.command(command, route, expect_response);
        let line = crate::jsonl::serialize_json_line(&command)?;
        if let Err(error) = stream.write_all(line.as_bytes()).await {
            if let Some(id) = command["id"].as_str() {
                self.frames.pending.remove(id);
            }
            return Err(error);
        }
        Ok(command)
    }
    pub async fn request(
        &mut self,
        command: Value,
        route: bool,
        mut on_event: impl FnMut(Value),
        on_response: impl FnOnce(&Value),
    ) -> std::io::Result<Value> {
        let kind = command["type"].as_str().unwrap_or_default().to_owned();
        let command = self.send(command, route, true).await?;
        let id = command["id"]
            .as_str()
            .expect("assigned request id")
            .to_owned();
        let response = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                match self.receive_wire().await? {
                    Some(ClientFrame::Response(response))
                        if response["id"].as_str() == Some(&id) =>
                    {
                        return Ok(response);
                    }
                    Some(ClientFrame::Response(reply)) => self.replies.push_back(reply),
                    Some(ClientFrame::Event(event)) => on_event(event),
                    Some(_) => {}
                    None => {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::BrokenPipe,
                            "RPC transport is gone",
                        ));
                    }
                }
            }
        })
        .await;
        self.frames.pending.remove(&id);
        let response = response.map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("Timeout waiting for response to {kind}. Stderr: "),
            )
        })??;
        on_response(&response);
        Ok(response)
    }
    pub async fn receive(&mut self) -> std::io::Result<Option<ClientFrame>> {
        if let Some(reply) = self.replies.pop_front() {
            return Ok(Some(ClientFrame::Response(reply)));
        }
        self.receive_wire().await
    }
    async fn receive_wire(&mut self) -> std::io::Result<Option<ClientFrame>> {
        use tokio::io::AsyncReadExt;
        let stream = self.stream.as_mut().ok_or_else(transport_gone)?;
        loop {
            if let Some(record) = self.lines.pop_front() {
                if let crate::jsonl::LineRecord::Line(line) = record {
                    return Ok(Some(self.frames.handle_line(&line)));
                }
                continue;
            }
            let mut bytes = [0; 8192];
            let count = stream.read(&mut bytes).await?;
            if count == 0 {
                self.lines.extend(self.reader.finish());
                if self.lines.is_empty() {
                    self.frames.reject_pending();
                    return Ok(None);
                }
                continue;
            }
            self.lines.extend(self.reader.push(&bytes[..count]));
        }
    }
    pub async fn open_session(
        &mut self,
        mut options: Value,
        mut on_event: impl FnMut(Value),
    ) -> std::io::Result<Value> {
        if self.frames.pending_open_session {
            return Err(std::io::Error::other(
                "An open_session request is already in flight",
            ));
        }
        options["type"] = "open_session".into();
        self.frames.pending_open_session = true;
        let mut open = SocketOpenGuard {
            client: self,
            settled: false,
        };
        let response = open
            .client
            .request(options, false, &mut on_event, |_| {})
            .await;
        open.settled = response.is_ok();
        drop(open);
        match response {
            Ok(response) if response["success"] == true => {
                let data = response["data"].clone();
                self.frames.session_id = data["sessionId"].as_str().map(str::to_owned);
                for event in self.frames.flush_pending_session_events() {
                    on_event(event);
                }
                Ok(data)
            }
            response => {
                self.frames.events.clear();
                self.frames.event_bytes = 0;
                match response {
                    Err(error) => Err(error),
                    Ok(response) => Err(std::io::Error::other(
                        response["error"]
                            .as_str()
                            .unwrap_or("RPC open_session failed"),
                    )),
                }
            }
        }
    }
    pub async fn close_session(
        &mut self,
        session_id: Option<&str>,
        on_event: impl FnMut(Value),
    ) -> std::io::Result<()> {
        let Some(session_id) = session_id
            .map(str::to_owned)
            .or_else(|| self.frames.session_id.clone())
            .filter(|id| !id.is_empty())
        else {
            return Ok(());
        };
        match self
            .request(
                serde_json::json!({"type":"close_session","sessionId":session_id}),
                false,
                on_event,
                |_| {},
            )
            .await
        {
            Ok(response) => {
                get_data(&response).map_err(std::io::Error::other)?;
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::BrokenPipe
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::NotConnected
                ) => {}
            Err(error) => return Err(error),
        }
        if self.frames.session_id.as_deref() == Some(&session_id) {
            self.frames.session_id = None;
        }
        Ok(())
    }
}
#[cfg(any(unix, windows))]
struct SocketOpenGuard<'a> {
    client: &'a mut RpcSocketClient,
    settled: bool,
}
#[cfg(any(unix, windows))]
impl Drop for SocketOpenGuard<'_> {
    fn drop(&mut self) {
        self.client.frames.pending_open_session = false;
        if !self.settled {
            self.client.stream.take();
            self.client.frames.session_id = None;
            self.client.frames.reject_pending();
            self.client.frames.flush_pending_session_events();
        }
    }
}

#[cfg(any(unix, windows))]
fn transport_gone() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::BrokenPipe, "RPC transport is gone")
}

#[cfg(not(any(unix, windows)))]
impl RpcSocketClient {
    pub async fn connect(_path: &std::path::Path) -> std::io::Result<Self> {
        Err(std::io::Error::other(
            "rpc host sockets are not supported on this platform yet",
        ))
    }
    pub async fn connect_authenticated(
        _path: &std::path::Path,
        _secret_path: &std::path::Path,
    ) -> std::io::Result<Self> {
        Err(std::io::Error::other(
            "rpc host sockets are not supported on this platform yet",
        ))
    }
    pub async fn send(
        &mut self,
        _command: Value,
        _route: bool,
        _expect_response: bool,
    ) -> std::io::Result<Value> {
        Err(std::io::Error::other(
            "rpc host sockets are not supported on this platform yet",
        ))
    }
    pub async fn request(
        &mut self,
        _command: Value,
        _route: bool,
        _on_event: impl FnMut(Value),
        _on_response: impl FnOnce(&Value),
    ) -> std::io::Result<Value> {
        Err(std::io::Error::other(
            "rpc host sockets are not supported on this platform yet",
        ))
    }
    pub async fn open_session(
        &mut self,
        _options: Value,
        _on_event: impl FnMut(Value),
    ) -> std::io::Result<Value> {
        Err(std::io::Error::other(
            "rpc host sockets are not supported on this platform yet",
        ))
    }
    pub async fn close_session(
        &mut self,
        _session_id: Option<&str>,
        _on_event: impl FnMut(Value),
    ) -> std::io::Result<()> {
        Err(std::io::Error::other(
            "rpc host sockets are not supported on this platform yet",
        ))
    }
    pub async fn prompt(
        &mut self,
        _message: &str,
        _options: Value,
        _on_event: impl FnMut(Value),
        _disposition: impl FnMut(&str),
        _preflight: impl FnMut(bool),
    ) -> std::io::Result<()> {
        Err(std::io::Error::other(
            "rpc host sockets are not supported on this platform yet",
        ))
    }
    pub async fn receive(&mut self) -> std::io::Result<Option<ClientFrame>> {
        Err(std::io::Error::other(
            "rpc host sockets are not supported on this platform yet",
        ))
    }
}
#[derive(Debug, PartialEq)]
pub enum ClientFrame {
    Response(Value),
    Event(Value),
    Ignored,
}

/// A command the host refused; `error_code` carries the typed code when the command defines one.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{message}")]
pub struct RpcCommandError {
    pub message: String,
    pub error_code: Option<String>,
    pub error_data: Option<Value>,
}
/// Transport-level failure kinds senpi's `isTransportGoneError` recognizes.
pub const RPC_TRANSPORT_GONE_CODE: &str = "rpc_transport_gone";
/// Whether an error means the shared host is unreachable (a caller should surface it as
/// transport loss rather than a command refusal).
pub fn is_transport_gone_error(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::NotConnected
            | std::io::ErrorKind::UnexpectedEof
    )
}
/// Typed client-error surface: a transport failure or a refused command.
#[derive(Debug, thiserror::Error)]
pub enum RpcClientError {
    #[error(transparent)]
    Transport(#[from] std::io::Error),
    #[error(transparent)]
    Command(#[from] RpcCommandError),
}
impl RpcClientError {
    pub fn error_code(&self) -> Option<&str> {
        match self {
            Self::Command(error) => error.error_code.as_deref(),
            Self::Transport(_) => Some(RPC_TRANSPORT_GONE_CODE),
        }
    }
    pub fn is_transport_gone(&self) -> bool {
        matches!(self, Self::Transport(_))
    }
}
pub type RpcClientResult<T> = Result<T, RpcClientError>;

/** The event families the shared-host proxy discriminates on (senpi `RpcClientEvent`). */
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RpcClientEventKind {
    AgentStart,
    AgentSettled,
    MessageStart,
    MessageUpdate,
    MessageEnd,
    EntryAppended,
    BashStart,
    BashEnd,
    BashExecutionUpdate,
    QueueUpdate,
    CompactionStart,
    CompactionEnd,
    AutoRetryStart,
    AutoRetryEnd,
    ModelChanged,
    ThinkingLevelChanged,
    ServiceTierChanged,
    SessionSettingsChanged,
    SessionInfoChanged,
    ExtensionUiRequest,
    ExtensionUiProgress,
    ExtensionEvent,
    ExtensionError,
    SessionReplaced,
    SessionParked,
    SessionClosed,
    CommandsChanged,
    LoadedSurfacesChanged,
    AuthAccountsChanged,
    AccountFailover,
    AuthLoginUrl,
    AuthLoginEnd,
}
/// Classify one wire record into the client-event families, or `None` for a record the
/// proxy ignores (responses, unknown additive records).
pub fn classify_rpc_client_event(value: &Value) -> Option<RpcClientEventKind> {
    use RpcClientEventKind as K;
    Some(match value["type"].as_str()? {
        "agent_start" => K::AgentStart,
        "agent_settled" => K::AgentSettled,
        "message_start" => K::MessageStart,
        "message_update" => K::MessageUpdate,
        "message_end" => K::MessageEnd,
        "entry_appended" => K::EntryAppended,
        "bash_start" => K::BashStart,
        "bash_end" => K::BashEnd,
        "bash_execution_update" => K::BashExecutionUpdate,
        "queue_update" => K::QueueUpdate,
        "compaction_start" => K::CompactionStart,
        "compaction_end" => K::CompactionEnd,
        "auto_retry_start" => K::AutoRetryStart,
        "auto_retry_end" => K::AutoRetryEnd,
        "model_changed" => K::ModelChanged,
        "thinking_level_changed" => K::ThinkingLevelChanged,
        "service_tier_changed" => K::ServiceTierChanged,
        "session_settings_changed" => K::SessionSettingsChanged,
        "session_info_changed" => K::SessionInfoChanged,
        "extension_ui_request" => K::ExtensionUiRequest,
        "extension_ui_progress" => K::ExtensionUiProgress,
        "extension_event" => K::ExtensionEvent,
        "extension_error" => K::ExtensionError,
        "session_replaced" => K::SessionReplaced,
        "session_parked" => K::SessionParked,
        "session_closed" => K::SessionClosed,
        "commands_changed" => K::CommandsChanged,
        "loaded_surfaces_changed" => K::LoadedSurfacesChanged,
        "auth_accounts_changed" => K::AuthAccountsChanged,
        "account_failover" => K::AccountFailover,
        "auth_login_url" => K::AuthLoginUrl,
        "auth_login_end" => K::AuthLoginEnd,
        _ => return None,
    })
}
/** Provider-account records are connection-level, not part of the agent event stream. */
pub fn is_provider_account_event(value: &Value) -> bool {
    matches!(
        value["type"].as_str(),
        Some("auth_accounts_changed" | "account_failover")
    )
}

pub type RpcEventListener = std::sync::Arc<dyn Fn(&Value) + Send + Sync>;
/// Handle that removes one listener when dropped, matching senpi's returned unsubscribe fn.
pub struct RpcClientUnsubscribe {
    listeners: std::sync::Arc<std::sync::Mutex<Vec<(u64, RpcEventListener)>>>,
    id: u64,
}
impl Drop for RpcClientUnsubscribe {
    fn drop(&mut self) {
        self.listeners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|(id, _)| *id != self.id);
    }
}
/// The success `data` of one response, or a typed refusal.
pub fn get_data(response: &Value) -> RpcClientResult<Value> {
    if response["success"] != true {
        return Err(RpcCommandError {
            message: response["error"].as_str().unwrap_or_default().into(),
            error_code: response["errorCode"].as_str().map(str::to_owned),
            error_data: response.get("errorData").cloned(),
        }
        .into());
    }
    Ok(response.get("data").cloned().unwrap_or(Value::Null))
}
/** The shared host's default endpoint for an agent directory (senpi `unix://` resolution). */
pub fn default_rpc_socket_path(agent_dir: &std::path::Path) -> std::path::PathBuf {
    agent_dir.join("rpc").join("rpc.sock")
}
pub use maho_core::agent_session::PromptDisposition;

/// The wire name of a prompt disposition (`started`, `queued`, `handled`).
pub fn prompt_disposition_name(disposition: PromptDisposition) -> &'static str {
    match disposition {
        PromptDisposition::Started => "started",
        PromptDisposition::Queued => "queued",
        PromptDisposition::Handled => "handled",
    }
}

/// senpi `QueuedInputDisposition`: what the host did with a steer or follow-up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueuedInputDisposition {
    Handled,
    Queued,
}
impl QueuedInputDisposition {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Handled => "handled",
            Self::Queued => "queued",
        }
    }
}

/// `list_sessions` flags (senpi `listSessions(options)`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ListSessionsOptions {
    pub observe: Option<bool>,
    pub include_workers: Option<bool>,
}

/// senpi `detachConnection()`'s answer: `"unsupported"`, or the sessions that still count this connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DetachConnectionOutcome {
    Unsupported,
    Detached { deferred: Vec<String> },
}

/** How a client reaches a host: an existing socket, or the endpoint `ensure_host` starts. */
#[derive(Debug, Clone, Default)]
pub struct RpcClientOptions {
    pub socket_path: Option<std::path::PathBuf>,
    pub agent_dir: Option<std::path::PathBuf>,
    pub cwd: Option<String>,
    pub env: std::collections::HashMap<String, String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub args: Vec<String>,
}
/// High-level client over the shared-host JSONL protocol: one connection, typed command
/// methods, and the event union the interactive proxy matches on (senpi `RpcClient`).
///
/// Commands take `&self`. Each frame is written under one async permit held for the whole
/// write, including `writable()` waits, and released before the per-id oneshot is awaited.
/// A background reader delivers replies and events, so a parked prompt does not block the
/// next `set_client_info`.
pub struct RpcClient {
    inner: std::sync::Arc<RpcMux>,
    #[cfg(any(unix, windows))]
    options: RpcClientOptions,
}

/// `RpcSocketClient::request` caps a polled wait at 30 seconds. The mux keeps that bound on
/// the oneshot, not on the write permit.
const RPC_RESPONSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

type PendingReply = std::io::Result<(Value, u64)>;

struct RpcMux {
    write: tokio::sync::Mutex<Option<RpcWriteHalf>>,
    reader: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    pending: std::sync::Mutex<
        std::collections::HashMap<String, tokio::sync::oneshot::Sender<PendingReply>>,
    >,
    frames: std::sync::Mutex<RpcClientFrames>,
    listeners: std::sync::Arc<std::sync::Mutex<Vec<(u64, RpcEventListener)>>>,
    next_listener: std::sync::Mutex<u64>,
    /// Incremented once per dispatched event. A response oneshot carries the value observed
    /// before that response, so a caller can tell events that arrived ahead of the reply.
    dispatch_seq: std::sync::Arc<std::sync::atomic::AtomicU64>,
    notify: tokio::sync::Notify,
    closed: std::sync::atomic::AtomicBool,
}

#[cfg(unix)]
type RpcWriteHalf = std::os::unix::net::UnixStream;
#[cfg(windows)]
type RpcWriteHalf = tokio::io::WriteHalf<RpcStream>;
#[cfg(not(any(unix, windows)))]
type RpcWriteHalf = ();

impl RpcMux {
    fn new() -> Self {
        Self {
            write: tokio::sync::Mutex::new(None),
            reader: std::sync::Mutex::new(None),
            pending: std::sync::Mutex::new(std::collections::HashMap::new()),
            frames: std::sync::Mutex::new(RpcClientFrames::for_socket()),
            listeners: std::sync::Arc::default(),
            next_listener: std::sync::Mutex::new(0),
            dispatch_seq: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            notify: tokio::sync::Notify::new(),
            closed: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn abort_reader(&self) {
        if let Some(reader) = self
            .reader
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            reader.abort();
        }
    }

    fn fail_pending(&self, error: std::io::Error) {
        let pending = std::mem::take(
            &mut *self
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for (_, tx) in pending {
            let _ = tx.send(Err(std::io::Error::new(error.kind(), error.to_string())));
        }
    }

    fn mark_closed(&self) {
        self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        self.notify.notify_waiters();
    }
}

impl Drop for RpcClient {
    fn drop(&mut self) {
        self.inner.abort_reader();
        self.inner.fail_pending(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "RPC transport is gone",
        ));
        self.inner.mark_closed();
    }
}

impl RpcClient {
    #[cfg(any(unix, windows))]
    pub fn new(options: RpcClientOptions) -> Self {
        Self {
            inner: std::sync::Arc::new(RpcMux::new()),
            options,
        }
    }
    #[cfg(not(any(unix, windows)))]
    pub fn new(_options: RpcClientOptions) -> Self {
        Self {
            inner: std::sync::Arc::new(RpcMux::new()),
        }
    }

    /// Connect to an endpoint directly.
    #[cfg(unix)]
    pub async fn connect(path: &std::path::Path) -> std::io::Result<Self> {
        Ok(Self::from_stream(
            tokio::net::UnixStream::connect(path).await?,
            RpcClientOptions::default(),
        ))
    }
    #[cfg(windows)]
    pub async fn connect(path: &std::path::Path) -> std::io::Result<Self> {
        Ok(Self::from_stream(
            connect_windows_pipe(path, None).await?,
            RpcClientOptions::default(),
        ))
    }
    #[cfg(not(any(unix, windows)))]
    pub async fn connect(_path: &std::path::Path) -> std::io::Result<Self> {
        Err(std::io::Error::other(
            "rpc host sockets are not supported on this platform yet",
        ))
    }

    #[cfg(any(unix, windows))]
    pub fn from_stream(stream: RpcStream, options: RpcClientOptions) -> Self {
        let client = Self::new(options);
        if let Err(error) = client.attach(stream) {
            client.inner.fail_pending(error);
            client.inner.mark_closed();
        }
        client
    }
    #[cfg(not(any(unix, windows)))]
    pub fn from_stream(_stream: RpcStream, options: RpcClientOptions) -> Self {
        Self::new(options)
    }

    /// Bring the transport up: connect to `options.socket_path`, or ensure a host serves the
    /// default endpoint for the agent directory.
    pub async fn start(&self) -> RpcClientResult<()> {
        self.start_with_public_proof(false).await
    }

    /// `host session` talks to the public endpoint; prove its key before sending session commands.
    pub(crate) async fn start_public(&self) -> RpcClientResult<()> {
        self.start_with_public_proof(true).await
    }

    async fn start_with_public_proof(&self, prove_endpoint: bool) -> RpcClientResult<()> {
        #[cfg(not(any(unix, windows)))]
        {
            let _ = prove_endpoint;
            Err(
                std::io::Error::other("rpc host sockets are not supported on this platform yet")
                    .into(),
            )
        }
        #[cfg(any(unix, windows))]
        {
            if self.inner.write.lock().await.is_some() {
                return Err(std::io::Error::other("Client already started").into());
            }
            let path = match &self.options.socket_path {
                Some(path) => path.clone(),
                None => {
                    let agent_dir = self.options.agent_dir.clone().unwrap_or_else(|| {
                        std::path::PathBuf::from(maho_core::config::get_agent_dir())
                    });
                    let socket = default_rpc_socket_path(&agent_dir);
                    let ensured =
                        crate::host_ensure::ensure_host(crate::host_ensure::EnsureHostOptions {
                            socket: socket.to_string_lossy().into_owned(),
                            agent_dir: Some(agent_dir),
                            host_args: self.options.args.clone(),
                            ..Default::default()
                        })
                        .await
                        .map_err(|error| {
                            RpcClientError::Transport(std::io::Error::other(error.to_string()))
                        })?;
                    std::path::PathBuf::from(ensured.socket)
                }
            };
            #[cfg(unix)]
            let stream = if prove_endpoint {
                let endpoint = path.to_str().ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid RPC endpoint")
                })?;
                let mut first = serde_json::json!({"type":"get_protocol_info","observe":true});
                if let Some(origin) = crate::host_observe_request::process_origin_host_instance() {
                    first[crate::host_observe_request::ORIGIN_HOST_INSTANCE_FIELD] = origin.into();
                }
                let (socket, info) = crate::host_probe::authenticated_host_socket(
                    endpoint,
                    &first,
                    crate::socket_transport::SOCKET_HANDSHAKE_TIMEOUT_MS,
                    self.options.agent_dir.as_deref(),
                )
                .await
                .map_err(|error| match error.downcast::<std::io::Error>() {
                    Ok(io) => *io,
                    Err(error) => std::io::Error::other(error),
                })?;
                if info["success"] != true {
                    return Err(std::io::Error::other(format!(
                        "RPC authentication probe refused on {endpoint}: {}",
                        info["error"].as_str().unwrap_or("unknown error")
                    ))
                    .into());
                }
                socket.into_stream()?
            } else {
                tokio::net::UnixStream::connect(&path).await?
            };
            // Windows authenticates inside `connect_windows_pipe` (secret-derived pipe address plus
            // the 32-byte handshake), so `prove_endpoint` is already satisfied there.
            #[cfg(windows)]
            let stream = {
                let _ = prove_endpoint;
                connect_windows_pipe(&path, None).await?
            };
            self.attach(stream)?;
            Ok(())
        }
    }

    /// Drop the transport. Listeners are retained so a caller can `start` again.
    pub async fn stop(&self) {
        self.inner.mark_closed();
        let mut write = self.inner.write.lock().await;
        *write = None;
        self.inner.abort_reader();
        self.inner.fail_pending(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "RPC transport is gone",
        ));
        {
            let mut frames = self
                .inner
                .frames
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            frames.session_id = None;
            frames.pending_open_session = false;
            frames.open_id = None;
            frames.pending.clear();
            frames.events.clear();
            frames.event_bytes = 0;
        }
    }

    /// Subscribe to every subsequent event record.
    pub fn on_event(&self, listener: RpcEventListener) -> RpcClientUnsubscribe {
        let mut next = self
            .inner
            .next_listener
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *next += 1;
        let id = *next;
        drop(next);
        self.inner
            .listeners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((id, listener));
        RpcClientUnsubscribe {
            listeners: self.inner.listeners.clone(),
            id,
        }
    }

    pub fn session_id(&self) -> Option<String> {
        self.inner
            .frames
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .session_id
            .clone()
    }

    #[cfg(any(unix, windows))]
    fn attach(&self, stream: RpcStream) -> std::io::Result<()> {
        #[cfg(unix)]
        let (read, write) = {
            let write = stream.into_std()?;
            write.set_nonblocking(true)?;
            let read = tokio::net::UnixStream::from_std(write.try_clone()?)?;
            (read, write)
        };
        #[cfg(windows)]
        let (read, write) = tokio::io::split(stream);
        // Install the write half before spawning the reader. `try_lock` is enough: `attach` runs
        // before any command, and `start` already observed an empty permit.
        match self.inner.write.try_lock() {
            Ok(mut guard) => {
                if guard.is_some() {
                    return Err(std::io::Error::other("Client already started"));
                }
                *guard = Some(write);
            }
            Err(_) => return Err(std::io::Error::other("RPC transport is not writable.")),
        }
        self.inner
            .closed
            .store(false, std::sync::atomic::Ordering::SeqCst);
        self.inner.abort_reader();
        let reader = spawn_reader(self.inner.clone(), read);
        *self
            .inner
            .reader
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(reader);
        Ok(())
    }

    async fn request_marked(
        &self,
        command: Value,
        route: bool,
    ) -> Result<(Value, u64), RpcClientError> {
        let kind = command
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let (id, line) = self.assign_frame(command, route)?;
        self.request_frame(id, line, &kind, None).await
    }

    async fn request_frame(
        &self,
        id: String,
        line: String,
        kind: &str,
        open: Option<&mut MuxOpenGuard<'_>>,
    ) -> RpcClientResult<(Value, u64)> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.inner
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id.clone(), tx);
        if let Err(error) = self.write_line(line.as_bytes(), open).await {
            self.inner
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&id);
            return Err(error.into());
        }
        // The write permit is gone. The caller waits on this oneshot only.
        match tokio::time::timeout(RPC_RESPONSE_TIMEOUT, rx).await {
            Ok(Ok(Ok(value))) => Ok(value),
            Ok(Ok(Err(error))) => Err(error.into()),
            Ok(Err(_)) => Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "RPC transport is gone",
            )
            .into()),
            Err(_) => {
                self.inner
                    .pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&id);
                Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("Timeout waiting for response to {kind}. Stderr: "),
                )
                .into())
            }
        }
    }

    async fn request_value(&self, command: Value, route: bool) -> RpcClientResult<Value> {
        get_data(&self.request_marked(command, route).await?.0)
    }

    async fn fire_and_forget(&self, command: Value, route: bool) -> RpcClientResult<()> {
        let (_id, line) = self.assign_frame(command, route)?;
        self.write_line(line.as_bytes(), None).await?;
        Ok(())
    }

    fn assign_frame(
        &self,
        command: Value,
        route: bool,
    ) -> Result<(String, String), RpcClientError> {
        let command = {
            let mut frames = self
                .inner
                .frames
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            frames.command(command, route, false)
        };
        let id = command
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let line = crate::jsonl::serialize_json_line(&command)
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        Ok((id, line))
    }

    /// Write one frame. The tokio permit stays held across `WouldBlock` / `writable()` waits so a
    /// second command cannot append bytes into the middle of this line. It is not held across the
    /// reply oneshot.
    async fn write_line(
        &self,
        line: &[u8],
        open: Option<&mut MuxOpenGuard<'_>>,
    ) -> std::io::Result<()> {
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (line, open);
            Err(std::io::Error::other(
                "rpc host sockets are not supported on this platform yet",
            ))
        }
        #[cfg(windows)]
        {
            use tokio::io::AsyncWriteExt;
            let mut guard = self.inner.write.lock().await;
            if self.inner.closed.load(std::sync::atomic::Ordering::SeqCst) || guard.is_none() {
                return Err(transport_gone());
            }
            if let Some(open) = open {
                open.started_write = true;
            }
            let mut frame = PartialPipeFrame {
                inner: &self.inner,
                pipe: &mut guard,
                offset: 0,
            };
            while frame.offset < line.len() {
                let notified = self.inner.notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.inner.closed.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err(transport_gone());
                }
                let pipe = frame.pipe.as_mut().ok_or_else(transport_gone)?;
                let count = tokio::select! {
                    result = pipe.write(&line[frame.offset..]) => result?,
                    () = notified => continue,
                };
                if count == 0 {
                    return Err(transport_gone());
                }
                frame.offset += count;
            }
            frame.offset = 0;
            Ok(())
        }
        #[cfg(unix)]
        {
            let mut guard = self.inner.write.lock().await;
            let socket = guard
                .as_mut()
                .ok_or_else(|| std::io::Error::other("RPC transport is not writable."))?;
            if let Some(open) = open {
                open.socket = Some(socket.try_clone()?);
            }
            let mut frame = PartialFrame { socket, offset: 0 };
            loop {
                let notified = self.inner.notify.notified();
                if self.inner.closed.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err(transport_gone());
                }
                if try_write_line(frame.socket, line, &mut frame.offset)? {
                    frame.offset = 0;
                    return Ok(());
                }
                let waiter = tokio::net::UnixStream::from_std(frame.socket.try_clone()?)?;
                tokio::select! {
                    ready = waiter.writable() => ready?,
                    _ = notified => {},
                }
            }
        }
    }

    pub async fn set_client_info(
        &self,
        width: f64,
        capabilities: Option<Vec<String>>,
    ) -> RpcClientResult<()> {
        let route = self.session_id().is_some();
        let mut command = serde_json::json!({"type": "set_client_info", "width": width});
        if let Some(capabilities) = capabilities {
            command["capabilities"] = serde_json::json!(capabilities);
        }
        self.fire_and_forget(command, route).await
    }

    /// `options` passes through verbatim, so `{"attended": false}` opens observationally (senpi `openSession`).
    pub async fn open_session(&self, mut options: Value) -> RpcClientResult<Value> {
        options["type"] = "open_session".into();
        let (id, line) = self.assign_frame(options, false)?;
        {
            let mut frames = self
                .inner
                .frames
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if frames.pending_open_session {
                return Err(
                    std::io::Error::other("An open_session request is already in flight").into(),
                );
            }
            frames.pending_open_session = true;
            frames.open_id = Some(id.clone());
        }
        let mut open = MuxOpenGuard {
            inner: &self.inner,
            id: &id,
            #[cfg(unix)]
            socket: None,
            #[cfg(windows)]
            started_write: false,
        };
        let (mut response, _) = self
            .request_frame(id.clone(), line, "open_session", Some(&mut open))
            .await?;
        if response["success"] != true && response["error"].as_str().unwrap_or_default().is_empty()
        {
            response["error"] = "RPC open_session failed".into();
        }
        get_data(&response)
    }

    pub async fn close_session(&self, session_id: Option<&str>) -> RpcClientResult<()> {
        let session_id = session_id
            .map(str::to_owned)
            .or_else(|| self.session_id())
            .filter(|id| !id.is_empty());
        let Some(session_id) = session_id else {
            return Ok(());
        };
        match self
            .request_marked(
                serde_json::json!({"type": "close_session", "sessionId": &session_id}),
                false,
            )
            .await
        {
            Ok((response, _)) => {
                get_data(&response)?;
            }
            Err(RpcClientError::Transport(error))
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::BrokenPipe
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::NotConnected
                ) => {}
            Err(error) => return Err(error),
        }
        let mut frames = self
            .inner
            .frames
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if frames.session_id.as_deref() == Some(session_id.as_str()) {
            frames.session_id = None;
        }
        Ok(())
    }

    /// senpi `listSessions(options)`: the host's session rows. `observe` marks the read so the host does
    /// not count it as activity; `include_workers` lists task children too. A reply without a session
    /// list is an error, never an empty listing.
    pub async fn list_sessions(&self, options: ListSessionsOptions) -> RpcClientResult<Vec<Value>> {
        let mut command = serde_json::json!({"type": "list_sessions"});
        if let Some(observe) = options.observe {
            command["observe"] = observe.into();
        }
        if let Some(include_workers) = options.include_workers {
            command["include_workers"] = include_workers.into();
        }
        let data = self.request_value(command, false).await?;
        match data.get("sessions").and_then(Value::as_array) {
            Some(sessions) => Ok(sessions.clone()),
            None => Err(RpcCommandError {
                message: "list_sessions answered without a session list".into(),
                error_code: None,
                error_data: None,
            }
            .into()),
        }
    }

    /// senpi `unloadSession`: `unload_session` for `session_id`, or this client's attached session. A
    /// refusal is an answer (`outcome: "refused"` with `reason` and `action`), returned rather than raised.
    /// `options` carries `interrupt`, `force`, `clearQueue`, `children` and `effectId` verbatim.
    pub async fn unload_session(
        &self,
        session_id: Option<&str>,
        mut options: Value,
    ) -> RpcClientResult<Value> {
        let Some(session_id) = session_id.map(str::to_owned).or_else(|| self.session_id()) else {
            return Err(std::io::Error::other("unload_session needs a session").into());
        };
        if !options.is_object() {
            options = serde_json::json!({});
        }
        options["type"] = "unload_session".into();
        options["sessionId"] = session_id.into();
        self.request_value(options, false).await
    }

    /// senpi `detachConnection` (senpi#3238): drop this connection's session attachments and wait until the
    /// host confirms. A host without the `detach_connection` capability is left to release on socket close.
    pub async fn detach_connection(&self) -> RpcClientResult<DetachConnectionOutcome> {
        let info = self
            .request_value(serde_json::json!({"type": "get_protocol_info"}), false)
            .await?;
        let supported = info
            .get("capabilities")
            .and_then(Value::as_array)
            .is_some_and(|capabilities| {
                capabilities
                    .iter()
                    .any(|value| value == crate::host_probe::DETACH_CONNECTION_CAPABILITY)
            });
        if !supported {
            return Ok(DetachConnectionOutcome::Unsupported);
        }
        let data = self
            .request_value(serde_json::json!({"type": "detach_connection"}), false)
            .await?;
        let deferred = data
            .get("deferred")
            .and_then(Value::as_array)
            .map(|ids| {
                ids.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        Ok(DetachConnectionOutcome::Detached { deferred })
    }
    pub async fn new_session(&self, parent_session: Option<&str>) -> RpcClientResult<Value> {
        self.request_value(
            serde_json::json!({"type": "new_session", "parentSession": parent_session}),
            true,
        )
        .await
    }
    pub async fn switch_session(
        &self,
        session_path: &str,
        cwd_override: Option<&str>,
    ) -> RpcClientResult<Value> {
        self.request_value(serde_json::json!({"type": "switch_session", "sessionPath": session_path, "cwdOverride": cwd_override}), true).await
    }
    pub async fn fork(&self, entry_id: &str, position: Option<&str>) -> RpcClientResult<Value> {
        self.request_value(
            serde_json::json!({"type": "fork", "entryId": entry_id, "position": position}),
            true,
        )
        .await
    }
    pub async fn clone(&self) -> RpcClientResult<Value> {
        self.request_value(serde_json::json!({"type": "clone"}), true)
            .await
    }
    pub async fn import_jsonl(
        &self,
        input_path: &str,
        cwd_override: Option<&str>,
    ) -> RpcClientResult<Value> {
        self.request_value(serde_json::json!({"type": "import_jsonl", "inputPath": input_path, "cwdOverride": cwd_override}), true).await
    }
    pub async fn append_session_entry(&self, entry: Value) -> RpcClientResult<()> {
        self.fire_and_forget(
            serde_json::json!({"type": "append_session_entry", "entry": entry}),
            true,
        )
        .await
    }
    pub async fn append_user_message(&self, content: Value) -> RpcClientResult<()> {
        self.fire_and_forget(
            serde_json::json!({"type": "append_user_message", "content": content}),
            true,
        )
        .await
    }
    pub async fn send_custom_message(
        &self,
        mut message: Value,
        options: Option<Value>,
    ) -> RpcClientResult<()> {
        message["type"] = "send_custom_message".into();
        if let Some(options) = options.and_then(|options| options.as_object().cloned()) {
            for (key, value) in options {
                message[key] = value;
            }
        }
        self.fire_and_forget(message, true).await
    }
    pub async fn get_state(&self) -> RpcClientResult<Value> {
        self.request_value(serde_json::json!({"type": "get_state"}), true)
            .await
    }
    pub async fn get_messages(&self) -> RpcClientResult<Value> {
        self.request_value(serde_json::json!({"type": "get_messages"}), true)
            .await
    }
    pub async fn get_session_stats(&self) -> RpcClientResult<Value> {
        self.request_value(serde_json::json!({"type": "get_session_stats"}), true)
            .await
    }
    pub async fn get_fork_messages(&self) -> RpcClientResult<Value> {
        self.request_value(serde_json::json!({"type": "get_fork_messages"}), true)
            .await
    }
    pub async fn get_entries(&self, since: Option<&str>) -> RpcClientResult<Value> {
        self.request_value(
            serde_json::json!({"type": "get_entries", "since": since}),
            true,
        )
        .await
    }
    pub async fn get_tree(&self) -> RpcClientResult<Value> {
        self.request_value(serde_json::json!({"type": "get_tree"}), true)
            .await
    }
    pub async fn get_last_assistant_text(&self) -> RpcClientResult<Value> {
        self.request_value(serde_json::json!({"type": "get_last_assistant_text"}), true)
            .await
    }
    pub async fn get_commands(&self) -> RpcClientResult<Value> {
        self.request_value(serde_json::json!({"type": "get_commands"}), true)
            .await
    }
    pub async fn get_media(
        &self,
        tool_call_id: &str,
        content_index: f64,
    ) -> RpcClientResult<Value> {
        self.request_value(serde_json::json!({"type": "get_media", "toolCallId": tool_call_id, "contentIndex": content_index}), true).await
    }
    pub async fn request_extension(
        &self,
        name: &str,
        data: Option<Value>,
    ) -> RpcClientResult<Value> {
        self.request_value(
            serde_json::json!({"type": "extension_request", "name": name, "data": data}),
            true,
        )
        .await
    }
    pub async fn get_provider_accounts(&self, provider: &str) -> RpcClientResult<Value> {
        self.request_value(
            serde_json::json!({"type": "get_provider_accounts", "provider": provider}),
            true,
        )
        .await
    }
    pub async fn pin_provider_account(
        &self,
        provider: &str,
        name: Option<&str>,
    ) -> RpcClientResult<()> {
        self.fire_and_forget(
            serde_json::json!({"type": "account_pin", "provider": provider, "name": name}),
            true,
        )
        .await
    }
    /// senpi `orderProviderAccounts`: sets the provider's account order; `None` clears it.
    pub async fn order_provider_accounts(
        &self,
        provider: &str,
        names: Option<&[String]>,
    ) -> RpcClientResult<()> {
        self.fire_and_forget(
            serde_json::json!({"type": "account_order", "provider": provider, "names": names}),
            true,
        )
        .await
    }
    /// senpi `continueFromLeaf`: answered once the turn was admitted; a refusal carries its code.
    pub async fn continue_from_leaf(&self) -> RpcClientResult<()> {
        self.request_value(serde_json::json!({"type": "continue_from_leaf"}), true)
            .await
            .map(|_| ())
    }
    /// senpi `getModelThinkingLevel`: `{ level, source, availableLevels }`.
    pub async fn get_model_thinking_level(
        &self,
        provider: &str,
        model_id: &str,
    ) -> RpcClientResult<Value> {
        self.request_value(
            serde_json::json!({"type": "get_model_thinking_level", "provider": provider, "modelId": model_id}),
            true,
        )
        .await
    }
    /// senpi `resolvePath`: a `ResolvedMessagePath`.
    pub async fn resolve_path(&self, path: &str) -> RpcClientResult<Value> {
        self.request_value(
            serde_json::json!({"type": "resolve_path", "path": path}),
            true,
        )
        .await
    }
    /// senpi `getEffectStatus`: one effect's status, read from `session_path`'s transcript when it names another file.
    pub async fn get_effect_status(
        &self,
        effect_id: &str,
        session_path: Option<&str>,
    ) -> RpcClientResult<Value> {
        let mut command = serde_json::json!({"type": "get_effect_status", "effectId": effect_id});
        if let Some(session_path) = session_path {
            command["sessionPath"] = session_path.into();
        }
        self.request_value(command, true).await
    }
    /// senpi `getPendingInputs`: every input still awaiting an outcome, plus an answer for each known id.
    pub async fn get_pending_inputs(
        &self,
        known_client_message_ids: Option<&[String]>,
    ) -> RpcClientResult<Value> {
        let mut command = serde_json::json!({"type": "get_pending_inputs"});
        if let Some(ids) = known_client_message_ids {
            command["knownClientMessageIds"] = ids.into();
        }
        self.request_value(command, true).await
    }
    /// senpi `setRetryFallback`: replaces a single-session rpc process's retry fallback profile.
    pub async fn set_retry_fallback(&self, retry_fallback: Value) -> RpcClientResult<()> {
        self.fire_and_forget(
            serde_json::json!({"type": "set_retry_fallback", "retryFallback": retry_fallback}),
            true,
        )
        .await
    }
    /// senpi `listEvalCells`: the session's eval cells.
    pub async fn list_eval_cells(&self) -> RpcClientResult<Value> {
        self.request_value(serde_json::json!({"type": "eval_cells.list"}), true)
            .await
    }
    /// senpi `peekEvalCell`: a bounded UTF-8 output tail; the host caps `tail_bytes` at 64 KiB.
    pub async fn peek_eval_cell(
        &self,
        cell_id: &str,
        tail_bytes: Option<u64>,
    ) -> RpcClientResult<Value> {
        let mut command = serde_json::json!({"type": "eval_cells.peek", "cellId": cell_id});
        if let Some(tail_bytes) = tail_bytes {
            command["tailBytes"] = tail_bytes.into();
        }
        self.request_value(command, true).await
    }
    /// senpi `stopEvalCell`: stops a session-owned cell and answers its confirmed terminal snapshot.
    pub async fn stop_eval_cell(&self, cell_id: &str) -> RpcClientResult<Value> {
        self.request_value(
            serde_json::json!({"type": "eval_cells.stop", "cellId": cell_id}),
            true,
        )
        .await
    }
    pub async fn remove_provider_account(&self, provider: &str, name: &str) -> RpcClientResult<()> {
        self.fire_and_forget(
            serde_json::json!({"type": "account_remove", "provider": provider, "name": name}),
            true,
        )
        .await
    }

    /// senpi `prompt`: the prompt's disposition once accepted. A refusal (`streaming`, ...) is a typed
    /// [`RpcCommandError`]; an older host that omits the disposition reads as `Handled`.
    pub async fn prompt(
        &self,
        message: &str,
        mut options: Value,
    ) -> RpcClientResult<PromptDisposition> {
        options["type"] = "prompt".into();
        options["message"] = message.into();
        let (response, _) = self.request_marked(options, true).await?;
        let data = get_data(&response)?;
        Ok(match data.get("disposition").and_then(Value::as_str) {
            Some("started") => PromptDisposition::Started,
            Some("queued") => PromptDisposition::Queued,
            _ => PromptDisposition::Handled,
        })
    }
    pub async fn steer(
        &self,
        message: &str,
        images: Option<Value>,
        enqueue_order: Option<f64>,
    ) -> RpcClientResult<()> {
        self.fire_and_forget(serde_json::json!({"type": "steer", "message": message, "images": images, "enqueueOrder": enqueue_order}), true).await
    }
    /// senpi `steer`: waits for the host's answer and returns the queued input's disposition (`Handled`
    /// from an older host that omits it). `steer` above stays fire-and-forget for the interactive proxy.
    pub async fn steer_with_disposition(
        &self,
        message: &str,
        images: Option<Value>,
        enqueue_order: Option<f64>,
    ) -> RpcClientResult<QueuedInputDisposition> {
        let data = self
            .request_value(
                serde_json::json!({"type": "steer", "message": message, "images": images, "enqueueOrder": enqueue_order}),
                true,
            )
            .await?;
        Ok(match data.get("disposition").and_then(Value::as_str) {
            Some("queued") => QueuedInputDisposition::Queued,
            _ => QueuedInputDisposition::Handled,
        })
    }
    pub async fn follow_up(
        &self,
        message: &str,
        images: Option<Value>,
        enqueue_order: Option<f64>,
    ) -> RpcClientResult<()> {
        self.fire_and_forget(serde_json::json!({"type": "follow_up", "message": message, "images": images, "enqueueOrder": enqueue_order}), true).await
    }
    pub async fn abort_with_intent(&self, intent: &str) -> RpcClientResult<Value> {
        self.request_value(serde_json::json!({"type":"abort","intent":intent}), true)
            .await
    }
    pub async fn abort(&self) -> RpcClientResult<()> {
        self.fire_and_forget(serde_json::json!({"type": "abort"}), true)
            .await
    }
    /// senpi `abortStrict`: abort with host refusals and transport loss surfaced to machine callers.
    pub async fn abort_strict(&self) -> RpcClientResult<()> {
        self.request_value(serde_json::json!({"type": "abort"}), true)
            .await
            .map(|_| ())
    }
    pub async fn abort_compaction(&self) -> RpcClientResult<()> {
        self.fire_and_forget(serde_json::json!({"type": "abort_compaction"}), true)
            .await
    }
    pub async fn abort_branch_summary(&self) -> RpcClientResult<()> {
        self.fire_and_forget(serde_json::json!({"type": "abort_branch_summary"}), true)
            .await
    }
    pub async fn abort_retry(&self) -> RpcClientResult<()> {
        self.fire_and_forget(serde_json::json!({"type": "abort_retry"}), true)
            .await
    }
    pub async fn abort_bash(&self) -> RpcClientResult<()> {
        self.fire_and_forget(serde_json::json!({"type": "abort_bash"}), true)
            .await
    }
    /// Address one daemon session by id: the shared host routes `abort` through its session-keyed catch-all, so an explicit `sessionId` ends THAT session's turn - the abort step of the `host_session_close` writer. The id-less `abort()` only reaches the client's own attached session.
    pub async fn abort_session(&self, session_id: &str) -> RpcClientResult<()> {
        self.fire_and_forget(
            serde_json::json!({"type": "abort", "sessionId": session_id}),
            true,
        )
        .await
    }
    pub async fn clear_queue(&self, abort_will_follow: Option<bool>) -> RpcClientResult<Value> {
        self.request_value(
            serde_json::json!({"type": "clear_queue", "abortWillFollow": abort_will_follow}),
            true,
        )
        .await
    }
    pub async fn get_steering_messages(&self) -> RpcClientResult<Value> {
        self.request_value(serde_json::json!({"type": "get_steering_messages"}), true)
            .await
    }
    pub async fn get_follow_up_messages(&self) -> RpcClientResult<Value> {
        self.request_value(serde_json::json!({"type": "get_follow_up_messages"}), true)
            .await
    }
    pub async fn record_bash_result(
        &self,
        command: &str,
        result: Value,
        exclude_from_context: Option<bool>,
    ) -> RpcClientResult<()> {
        self.fire_and_forget(serde_json::json!({"type": "record_bash_result", "command": command, "result": result, "excludeFromContext": exclude_from_context}), true).await
    }
    pub async fn set_label(&self, entry_id: &str, label: Option<&str>) -> RpcClientResult<()> {
        self.fire_and_forget(
            serde_json::json!({"type": "set_label", "entryId": entry_id, "label": label}),
            true,
        )
        .await
    }
    pub async fn send_extension_ui_response(&self, response: Value) -> RpcClientResult<()> {
        self.fire_and_forget(response, true).await
    }
    pub async fn send_extension_ui_progress(&self, progress: Value) -> RpcClientResult<()> {
        self.fire_and_forget(progress, true).await
    }
    pub async fn set_model(&self, provider: &str, model_id: &str) -> RpcClientResult<Value> {
        self.request_value(
            serde_json::json!({"type": "set_model", "provider": provider, "modelId": model_id}),
            true,
        )
        .await
    }
    pub async fn cycle_model(&self, direction: &str) -> RpcClientResult<Value> {
        self.request_value(
            serde_json::json!({"type": "cycle_model", "direction": direction}),
            true,
        )
        .await
    }
    pub async fn get_available_models(&self) -> RpcClientResult<Value> {
        self.request_value(serde_json::json!({"type": "get_available_models"}), true)
            .await
    }
    pub async fn set_thinking_level(
        &self,
        level: &str,
        scope: Option<&str>,
    ) -> RpcClientResult<Value> {
        self.request_value(
            serde_json::json!({"type": "set_thinking_level", "level": level, "scope": scope}),
            true,
        )
        .await
    }
    pub async fn cycle_thinking_level(&self) -> RpcClientResult<Value> {
        self.request_value(serde_json::json!({"type": "cycle_thinking_level"}), true)
            .await
    }
    pub async fn get_available_thinking_levels(&self) -> RpcClientResult<Value> {
        self.request_value(
            serde_json::json!({"type": "get_available_thinking_levels"}),
            true,
        )
        .await
    }
    pub async fn set_fast_mode(&self, enabled: bool) -> RpcClientResult<Value> {
        self.request_value(
            serde_json::json!({"type": "set_fast_mode", "enabled": enabled}),
            true,
        )
        .await
    }
    pub async fn get_fast_mode(&self) -> RpcClientResult<Value> {
        self.request_value(serde_json::json!({"type": "get_fast_mode"}), true)
            .await
    }
    pub async fn set_steering_mode(&self, mode: &str) -> RpcClientResult<()> {
        self.fire_and_forget(
            serde_json::json!({"type": "set_steering_mode", "mode": mode}),
            true,
        )
        .await
    }
    pub async fn set_follow_up_mode(&self, mode: &str) -> RpcClientResult<()> {
        self.fire_and_forget(
            serde_json::json!({"type": "set_follow_up_mode", "mode": mode}),
            true,
        )
        .await
    }
    pub async fn set_auto_compaction(&self, enabled: bool) -> RpcClientResult<()> {
        self.fire_and_forget(
            serde_json::json!({"type": "set_auto_compaction", "enabled": enabled}),
            true,
        )
        .await
    }
    pub async fn set_auto_retry(&self, enabled: bool) -> RpcClientResult<()> {
        self.fire_and_forget(
            serde_json::json!({"type": "set_auto_retry", "enabled": enabled}),
            true,
        )
        .await
    }
    pub async fn set_favorite_models(&self, models: Value) -> RpcClientResult<()> {
        self.fire_and_forget(
            serde_json::json!({"type": "set_favorite_models", "models": models}),
            true,
        )
        .await
    }
    pub async fn set_scoped_models(&self, models: Value) -> RpcClientResult<()> {
        self.fire_and_forget(
            serde_json::json!({"type": "set_scoped_models", "models": models}),
            true,
        )
        .await
    }
    pub async fn set_session_context(
        &self,
        context: std::collections::BTreeMap<String, Option<String>>,
    ) -> RpcClientResult<Value> {
        self.request_value(
            serde_json::json!({"type":"set_session_context","patch":context}),
            true,
        )
        .await
    }
    pub async fn hold_input(
        &self,
        input_id: &str,
        revision: u64,
        text: &str,
        parent_session_id: Option<&str>,
    ) -> RpcClientResult<Value> {
        let mut command = serde_json::json!({"type":"hold_input","inputId":input_id,"revision":revision,"text":text});
        if let Some(parent) = parent_session_id {
            command["parentSessionId"] = parent.into();
        }
        self.request_value(command, true).await
    }
    pub async fn withdraw_held_input(&self, input_id: &str) -> RpcClientResult<Value> {
        self.request_value(
            serde_json::json!({"type":"withdraw_held_input","inputId":input_id}),
            true,
        )
        .await
    }
    pub async fn pause_for_run(
        &self,
        parent_session_id: &str,
        parent_pause_seq: u64,
        run_ref: maho_core::run_holds::RunRef,
    ) -> RpcClientResult<Value> {
        self.request_value(serde_json::json!({"type":"pause_for_run","parentSessionId":parent_session_id,"parentPauseSeq":parent_pause_seq,"runRef":run_ref}),true).await
    }
    pub async fn resume_for_run(
        &self,
        parent_session_id: &str,
        parent_pause_seq: u64,
        resume_id: &str,
        child_seq_cutoff: u64,
    ) -> RpcClientResult<Value> {
        self.request_value(serde_json::json!({"type":"resume_for_run","parentSessionId":parent_session_id,"parentPauseSeq":parent_pause_seq,"resumeId":resume_id,"childSeqCutoff":child_seq_cutoff}),true).await
    }
    pub async fn resume_session_with_options(&self, options: Value) -> RpcClientResult<Value> {
        let mut command = options;
        command["type"] = "resume_session".into();
        self.request_value(command, true).await
    }
    /// Release a held wake on the routed session (senpi `resumeSession`).
    pub async fn resume_session(&self) -> RpcClientResult<()> {
        self.request_value(serde_json::json!({"type": "resume_session"}), true)
            .await
            .map(|_| ())
    }
    /// Report that the user started typing a draft, so a first-activity prompt-cache prewarm can run (senpi#3859).
    pub async fn record_draft_activity(&self) -> RpcClientResult<()> {
        self.request_value(
            serde_json::json!({"type": "record_user_activity", "kind": "draft"}),
            true,
        )
        .await
        .map(|_| ())
    }
    pub async fn set_session_name(&self, name: &str) -> RpcClientResult<()> {
        self.fire_and_forget(
            serde_json::json!({"type": "set_session_name", "name": name}),
            true,
        )
        .await
    }
    pub async fn reload(&self) -> RpcClientResult<Value> {
        self.request_value(serde_json::json!({"type": "reload"}), true)
            .await
    }
    pub async fn check_reload_veto(&self) -> RpcClientResult<Value> {
        self.request_value(serde_json::json!({"type": "check_reload_veto"}), true)
            .await
    }
    pub async fn compact(&self, custom_instructions: Option<&str>) -> RpcClientResult<Value> {
        self.request_value(
            serde_json::json!({"type": "compact", "customInstructions": custom_instructions}),
            true,
        )
        .await
    }
    pub async fn navigate_tree(
        &self,
        target_id: &str,
        mut options: Value,
    ) -> RpcClientResult<Value> {
        options["type"] = "navigate_tree".into();
        options["targetId"] = target_id.into();
        self.request_value(options, true).await
    }
    pub async fn edit_assistant_message(
        &self,
        entry_id: &str,
        text: &str,
        mut options: Value,
    ) -> RpcClientResult<Value> {
        options["type"] = "edit_assistant_message".into();
        options["entryId"] = entry_id.into();
        options["text"] = text.into();
        self.request_value(options, true).await
    }
    pub async fn edit_user_message(
        &self,
        entry_id: &str,
        text: &str,
        mut options: Value,
    ) -> RpcClientResult<Value> {
        options["type"] = "edit_user_message".into();
        options["entryId"] = entry_id.into();
        options["text"] = text.into();
        self.request_value(options, true).await
    }
    pub async fn bash(&self, command: &str, mut options: Value) -> RpcClientResult<Value> {
        options["type"] = "bash".into();
        options["command"] = command.into();
        self.request_value(options, true).await
    }
    pub async fn cleanup_bash_output(&self, path: &str) -> RpcClientResult<()> {
        self.fire_and_forget(
            serde_json::json!({"type": "cleanup_bash_output", "path": path}),
            true,
        )
        .await
    }
    pub async fn export_jsonl(&self, output_path: Option<&str>) -> RpcClientResult<Value> {
        self.request_value(
            serde_json::json!({"type": "export_jsonl", "outputPath": output_path}),
            true,
        )
        .await
    }
    pub async fn export_html(
        &self,
        output_path: Option<&str>,
        theme_name: Option<&str>,
    ) -> RpcClientResult<Value> {
        self.request_value(serde_json::json!({"type": "export_html", "outputPath": output_path, "themeName": theme_name}), true).await
    }

    /// Wait for `agent_settled`, bounded by `timeout`.
    pub async fn wait_for_idle(&self, timeout: std::time::Duration) -> RpcClientResult<()> {
        let settled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = settled.clone();
        let _subscription = self.on_event(std::sync::Arc::new(move |event| {
            if event.get("type").and_then(Value::as_str) == Some("agent_settled") {
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }));
        match tokio::time::timeout(timeout, self.wait_until(settled)).await {
            Ok(result) => result,
            Err(_) => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "Timeout waiting for agent to become idle",
            )
            .into()),
        }
    }

    /// Collect agent events until `agent_settled`, dropping connection-level records.
    pub async fn collect_events(
        &self,
        timeout: std::time::Duration,
    ) -> RpcClientResult<Vec<Value>> {
        match tokio::time::timeout(timeout, self.collect_events_inner()).await {
            Ok(result) => result,
            Err(_) => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "Timeout collecting events",
            )
            .into()),
        }
    }

    /// Send a prompt and return every event up to settle.
    pub async fn prompt_and_wait(
        &self,
        message: &str,
        images: Option<Value>,
        timeout: std::time::Duration,
    ) -> RpcClientResult<Vec<Value>> {
        match tokio::time::timeout(timeout, self.prompt_and_wait_inner(message, images)).await {
            Ok(result) => result,
            Err(_) => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "Timeout collecting events",
            )
            .into()),
        }
    }

    async fn wait_until(
        &self,
        settled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> RpcClientResult<()> {
        loop {
            let notified = std::pin::pin!(self.inner.notify.notified());
            if settled.load(std::sync::atomic::Ordering::SeqCst) {
                return Ok(());
            }
            if self.inner.closed.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "RPC transport is gone",
                )
                .into());
            }
            notified.await;
        }
    }

    async fn collect_events_inner(&self) -> RpcClientResult<Vec<Value>> {
        let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let captured = recorded.clone();
        let _subscription = self.on_event(std::sync::Arc::new(move |event| {
            captured
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(event.clone());
        }));
        loop {
            let notified = std::pin::pin!(self.inner.notify.notified());
            if let Some(events) = fold_collected(
                &recorded
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            ) {
                return Ok(events);
            }
            if self.inner.closed.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "RPC transport is gone",
                )
                .into());
            }
            notified.await;
        }
    }

    async fn prompt_and_wait_inner(
        &self,
        message: &str,
        images: Option<Value>,
    ) -> RpcClientResult<Vec<Value>> {
        let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(u64, Value)>::new()));
        let seq = self.inner.dispatch_seq.clone();
        let captured = recorded.clone();
        let _subscription = self.on_event(std::sync::Arc::new(move |event| {
            let n = seq.load(std::sync::atomic::Ordering::SeqCst);
            captured
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((n, event.clone()));
        }));
        let (response, mark) = self
            .request_marked(
                serde_json::json!({"type": "prompt", "message": message, "images": images}),
                true,
            )
            .await?;
        get_data(&response)?;
        loop {
            let notified = std::pin::pin!(self.inner.notify.notified());
            let (events, settled) = fold_prompt_events(
                &recorded
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                mark,
            );
            if settled {
                return Ok(events);
            }
            if self.inner.closed.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "RPC transport is gone",
                )
                .into());
            }
            notified.await;
        }
    }
}

fn dispatch_event(inner: &RpcMux, event: &Value) {
    inner
        .dispatch_seq
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let listeners = inner
        .listeners
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    for (_, listener) in listeners {
        listener(event);
    }
    inner.notify.notify_waiters();
}

#[cfg(any(unix, windows))]
fn on_line(inner: &RpcMux, line: &str) {
    let Ok(value) = serde_json::from_str::<Value>(line) else {
        return;
    };
    if value.get("type").and_then(Value::as_str) == Some("response") {
        if let Some(id) = value.get("id").and_then(Value::as_str) {
            let replay = {
                let mut frames = inner
                    .frames
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if frames.open_id.as_deref() == Some(id) {
                    frames.open_id = None;
                    frames.pending_open_session = false;
                    if value["success"] == true {
                        frames.session_id = value["data"]["sessionId"].as_str().map(str::to_owned);
                        frames.flush_pending_session_events()
                    } else {
                        frames.events.clear();
                        frames.event_bytes = 0;
                        Vec::new()
                    }
                } else {
                    Vec::new()
                }
            };
            for event in replay {
                dispatch_event(inner, &event);
            }
            let Some(tx) = inner
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(id)
            else {
                return;
            };
            let seq = inner.dispatch_seq.load(std::sync::atomic::Ordering::SeqCst);
            let _ = tx.send(Ok((value, seq)));
        }
        return;
    }
    let frame = {
        let mut frames = inner
            .frames
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        frames.handle_line(line)
    };
    if let ClientFrame::Event(event) = frame {
        dispatch_event(inner, &event);
    }
}

fn fold_collected(events: &[Value]) -> Option<Vec<Value>> {
    let mut out = Vec::new();
    for event in events {
        if skip_stream_event(event) {
            continue;
        }
        let settled = event.get("type").and_then(Value::as_str) == Some("agent_settled");
        out.push(event.clone());
        if settled {
            return Some(out);
        }
    }
    None
}

fn fold_prompt_events(events: &[(u64, Value)], mark: u64) -> (Vec<Value>, bool) {
    let mut out = Vec::new();
    let mut settled = false;
    for (seq, event) in events {
        if settled {
            break;
        }
        if *seq <= mark {
            if classify_rpc_client_event(event).is_some() && !is_provider_account_event(event) {
                settled = event.get("type").and_then(Value::as_str) == Some("agent_settled");
                out.push(event.clone());
            }
        } else if !skip_stream_event(event) {
            settled = event.get("type").and_then(Value::as_str) == Some("agent_settled");
            out.push(event.clone());
        }
    }
    (out, settled)
}

fn skip_stream_event(event: &Value) -> bool {
    is_provider_account_event(event)
        || matches!(
            event.get("type").and_then(Value::as_str),
            Some(
                "extension_event"
                    | "bash_start"
                    | "bash_end"
                    | "extension_ui_request"
                    | "session_replaced"
                    | "session_parked"
                    | "session_released"
                    | "session_archived_changed"
                    | "session_settled_changed"
                    | "secret_input_settled"
                    | "queued"
                    | "socket_closing"
                    | "message_tool_arguments_reset"
            )
        )
}

struct MuxOpenGuard<'a> {
    inner: &'a RpcMux,
    id: &'a str,
    #[cfg(unix)]
    socket: Option<RpcWriteHalf>,
    #[cfg(windows)]
    started_write: bool,
}

impl Drop for MuxOpenGuard<'_> {
    fn drop(&mut self) {
        #[cfg(windows)]
        let mut fail_all = false;
        {
            let mut frames = self
                .inner
                .frames
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if frames.open_id.as_deref() == Some(self.id) {
                #[cfg(unix)]
                if let Some(socket) = &self.socket {
                    let _ = socket.shutdown(std::net::Shutdown::Both);
                    self.inner.mark_closed();
                    frames.session_id = None;
                }
                #[cfg(windows)]
                if self.started_write {
                    self.inner.mark_closed();
                    self.inner.abort_reader();
                    if let Ok(mut pipe) = self.inner.write.try_lock() {
                        drop(pipe.take());
                    }
                    frames.session_id = None;
                    fail_all = true;
                }
                frames.open_id = None;
                frames.pending_open_session = false;
                frames.events.clear();
                frames.event_bytes = 0;
                self.inner
                    .pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(self.id);
            }
        }
        #[cfg(windows)]
        if fail_all {
            self.inner.fail_pending(transport_gone());
        }
    }
}

#[cfg(windows)]
struct PartialPipeFrame<'a> {
    inner: &'a RpcMux,
    pipe: &'a mut Option<RpcWriteHalf>,
    offset: usize,
}

#[cfg(windows)]
impl Drop for PartialPipeFrame<'_> {
    fn drop(&mut self) {
        if self.offset != 0 || self.inner.closed.load(std::sync::atomic::Ordering::SeqCst) {
            self.inner.mark_closed();
            self.inner.abort_reader();
            drop(self.pipe.take());
            self.inner.fail_pending(transport_gone());
        }
    }
}

#[cfg(unix)]
struct PartialFrame<'a> {
    socket: &'a mut RpcWriteHalf,
    offset: usize,
}

#[cfg(unix)]
impl Drop for PartialFrame<'_> {
    fn drop(&mut self) {
        if self.offset != 0 {
            let _ = self.socket.shutdown(std::net::Shutdown::Both);
        }
    }
}

#[cfg(unix)]
fn try_write_line(
    socket: &mut RpcWriteHalf,
    line: &[u8],
    offset: &mut usize,
) -> std::io::Result<bool> {
    use std::io::Write;
    while *offset < line.len() {
        match socket.write(&line[*offset..]) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "RPC transport is gone",
                ));
            }
            Ok(count) => *offset += count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(false),
            Err(error) => return Err(error),
        }
    }
    Ok(true)
}

#[cfg(any(unix, windows))]
fn spawn_reader(
    inner: std::sync::Arc<RpcMux>,
    mut read: impl tokio::io::AsyncRead + Unpin + Send + 'static,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut reader = crate::jsonl::JsonlLineReader::default();
        let mut buf = [0u8; 8192];
        loop {
            let count = match read.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(count) => count,
            };
            for record in reader.push(&buf[..count]) {
                if let crate::jsonl::LineRecord::Line(line) = record {
                    on_line(&inner, &line);
                }
            }
        }
        for record in reader.finish() {
            if let crate::jsonl::LineRecord::Line(line) = record {
                on_line(&inner, &line);
            }
        }
        inner.fail_pending(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "RPC transport is gone",
        ));
        inner.mark_closed();
    })
}

#[derive(Default)]
pub struct RpcClientFrames {
    request_id: u64,
    pending: BTreeSet<String>,
    pub session_id: Option<String>,
    pub pending_open_session: bool,
    open_id: Option<String>,
    events: VecDeque<(String, Value, usize)>,
    event_bytes: usize,
    /// senpi rpc-client.ts `originHost`: the host generation this client runs in, stamped on every socket request.
    pub origin_host: Option<String>,
}
impl RpcClientFrames {
    /// Frames for a socket client of this process: requests carry its origin host generation.
    pub fn for_socket() -> Self {
        Self {
            origin_host: crate::host_observe_request::process_origin_host_instance(),
            ..Self::default()
        }
    }
    pub fn command(&mut self, mut command: Value, route: bool, expect_response: bool) -> Value {
        let own_id = matches!(
            command["type"].as_str(),
            Some("extension_ui_response" | "extension_ui_progress")
        )
        .then(|| command["id"].as_str().map(str::to_owned))
        .flatten();
        let id = own_id.clone().unwrap_or_else(|| {
            self.request_id += 1;
            format!("req_{}", self.request_id)
        });
        if route
            && command.get("sessionId").is_none()
            && let Some(session) = &self.session_id
        {
            command["sessionId"] = session.clone().into();
        }
        if own_id.is_none() {
            command["id"] = id.clone().into();
        }
        if let Some(origin) = &self.origin_host {
            command[crate::host_observe_request::ORIGIN_HOST_INSTANCE_FIELD] =
                origin.clone().into();
        }
        if expect_response {
            self.pending.insert(id);
        }
        command
    }
    pub fn handle_line(&mut self, line: &str) -> ClientFrame {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            return ClientFrame::Ignored;
        };
        if value["type"] == "response"
            && let Some(id) = value["id"].as_str()
            && self.pending.remove(id)
        {
            return ClientFrame::Response(value);
        }
        if let Some(session) = value["sessionId"].as_str()
            && Some(session) != self.session_id.as_deref()
        {
            if self.pending_open_session {
                let bytes = line.len();
                self.events.push_back((session.into(), value, bytes));
                self.event_bytes += bytes;
                while self.events.len() > MAX_PENDING_SESSION_EVENTS
                    || self.event_bytes > MAX_PENDING_SESSION_EVENT_BYTES
                {
                    if let Some((_, _, bytes)) = self.events.pop_front() {
                        self.event_bytes -= bytes;
                    }
                }
            }
            return ClientFrame::Ignored;
        }
        ClientFrame::Event(value)
    }
    pub fn flush_pending_session_events(&mut self) -> Vec<Value> {
        self.event_bytes = 0;
        self.events
            .drain(..)
            .filter(|(session, _, _)| Some(session) == self.session_id.as_ref())
            .map(|(_, value, _)| value)
            .collect()
    }
    pub fn reject_pending(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending).into_iter().collect()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn ui_reply_keeps_host_id_and_session_route_is_not_overwritten() {
        let mut client = RpcClientFrames {
            session_id: Some("s".into()),
            ..Default::default()
        };
        let reply = client.command(
            json!({"type":"extension_ui_response","id":"ui"}),
            true,
            false,
        );
        assert_eq!(reply["id"], "ui");
        assert_eq!(reply["sessionId"], "s");
        let command = client.command(json!({"type":"abort","sessionId":"other"}), true, true);
        assert_eq!(command["id"], "req_1");
        assert_eq!(command["sessionId"], "other");
        assert!(
            command
                .get(crate::host_observe_request::ORIGIN_HOST_INSTANCE_FIELD)
                .is_none()
        );
        assert!(matches!(
            client.handle_line(r#"{"type":"response","id":"req_1","success":true}"#),
            ClientFrame::Response(_)
        ));
    }
    // senpi rpc-client.ts: a socket client stamps its origin host generation on every request it frames.
    #[test]
    fn a_socket_request_carries_the_origin_host_generation() {
        let mut client = RpcClientFrames {
            origin_host: Some("g1".into()),
            ..Default::default()
        };
        let command = client.command(json!({"type":"get_state"}), false, true);
        assert_eq!(
            command[crate::host_observe_request::ORIGIN_HOST_INSTANCE_FIELD],
            "g1"
        );
    }
    #[test]
    fn startup_events_replay_only_for_selected_lease() {
        let mut client = RpcClientFrames {
            pending_open_session: true,
            ..Default::default()
        };
        client.handle_line(r#"{"type":"agent_start","sessionId":"s"}"#);
        client.handle_line(r#"{"type":"agent_start","sessionId":"other"}"#);
        client.session_id = Some("s".into());
        assert_eq!(client.flush_pending_session_events().len(), 1);
        assert!(client.flush_pending_session_events().is_empty());
    }
    #[test]
    fn retention_drops_oldest_at_record_budget() {
        let mut client = RpcClientFrames {
            pending_open_session: true,
            ..Default::default()
        };
        for index in 0..513 {
            client.handle_line(&json!({"sessionId":"s","index":index}).to_string());
        }
        client.session_id = Some("s".into());
        let events = client.flush_pending_session_events();
        assert_eq!(events.len(), 512);
        assert_eq!(events[0]["index"], 1);
    }
    #[test]
    fn startup_retention_counts_utf8_bytes_and_releases_debt_after_replay() {
        let mut client = RpcClientFrames {
            pending_open_session: true,
            ..Default::default()
        };
        let payload = "\u{1f600}".repeat(MAX_PENDING_SESSION_EVENT_BYTES / 8);
        let first = json!({"sessionId":"s","index":1,"payload":payload}).to_string();
        let second = json!({"sessionId":"s","index":2,"payload":payload}).to_string();
        assert!(first.len() + second.len() > MAX_PENDING_SESSION_EVENT_BYTES);
        assert!(first.chars().count() + second.chars().count() < MAX_PENDING_SESSION_EVENT_BYTES);
        assert_eq!(client.handle_line(&first), ClientFrame::Ignored);
        assert_eq!(client.handle_line(&second), ClientFrame::Ignored);
        client.session_id = Some("s".into());
        let events = client.flush_pending_session_events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["index"], 2);
        assert_eq!(client.event_bytes, 0);
        assert!(client.events.is_empty());
    }
    #[test]
    fn client_event_union_classifies_known_records_only() {
        use RpcClientEventKind as K;
        for (kind, expected) in [
            ("agent_start", K::AgentStart),
            ("agent_settled", K::AgentSettled),
            ("message_update", K::MessageUpdate),
            ("session_replaced", K::SessionReplaced),
            ("session_parked", K::SessionParked),
            ("extension_ui_request", K::ExtensionUiRequest),
            ("bash_execution_update", K::BashExecutionUpdate),
            ("queue_update", K::QueueUpdate),
            ("session_settings_changed", K::SessionSettingsChanged),
            ("thinking_level_changed", K::ThinkingLevelChanged),
        ] {
            assert_eq!(
                classify_rpc_client_event(&json!({"type":kind})),
                Some(expected)
            );
        }
        assert_eq!(
            classify_rpc_client_event(&json!({"type":"response","success":true})),
            None
        );
        assert_eq!(
            classify_rpc_client_event(&json!({"type":"some_future_record"})),
            None
        );
        assert!(is_provider_account_event(
            &json!({"type":"account_failover"})
        ));
        assert!(!is_provider_account_event(&json!({"type":"agent_start"})));
    }
    #[test]
    fn get_data_surfaces_the_typed_refusal_and_success_data() {
        let refused=get_data(&json!({"type":"response","success":false,"error":"stale","errorCode":"stale_leaf","errorData":{"leafId":"one"}})).unwrap_err();
        assert_eq!(refused.error_code(), Some("stale_leaf"));
        assert!(!refused.is_transport_gone());
        let data =
            get_data(&json!({"type":"response","success":true,"data":{"level":"high"}})).unwrap();
        assert_eq!(data["level"], "high");
        assert_eq!(
            get_data(&json!({"type":"response","success":true})).unwrap(),
            Value::Null
        );
    }
    #[test]
    fn transport_gone_and_default_endpoint() {
        assert!(is_transport_gone_error(&std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "RPC socket closed"
        )));
        assert!(!is_transport_gone_error(&std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "bad"
        )));
        assert_eq!(
            default_rpc_socket_path(std::path::Path::new("/agent")),
            std::path::Path::new("/agent/rpc/rpc.sock")
        );
        assert!(RpcClientError::Transport(std::io::Error::other("x")).is_transport_gone());
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn request_value_returns_data_and_dispatches_events_to_listeners() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (client_stream, host) = tokio::net::UnixStream::pair().unwrap();
        let client = RpcClient::from_stream(client_stream, RpcClientOptions::default());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = seen.clone();
        let _subscription = client.on_event(std::sync::Arc::new(move |event| {
            captured
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(event.clone())
        }));
        let serve = async move {
            let (read, mut write) = host.into_split();
            let mut lines = BufReader::new(read).lines();
            let request: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(request["type"], "get_state");
            let id = request["id"].as_str().unwrap();
            write
                .write_all(format!("{}\n", serde_json::json!({"type":"agent_start"})).as_bytes())
                .await
                .unwrap();
            write.write_all(format!("{}\n",serde_json::json!({"type":"response","id":id,"success":true,"data":{"isStreaming":false}})).as_bytes()).await.unwrap();
        };
        let (state, ()) = tokio::join!(client.get_state(), serve);
        assert_eq!(state.unwrap()["isStreaming"], false);
        assert_eq!(
            seen.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            1
        );
        assert_eq!(
            classify_rpc_client_event(&seen.lock().unwrap()[0]),
            Some(RpcClientEventKind::AgentStart)
        );
    }
    /// senpi `getModelThinkingLevel`/`resolvePath`/`continueFromLeaf`: each sends its command and answers its data.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_session_reads_send_their_commands_and_answer_their_data() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (client_stream, host) = tokio::net::UnixStream::pair().unwrap();
        let client = RpcClient::from_stream(client_stream, RpcClientOptions::default());
        let serve = async move {
            let (read, mut write) = host.into_split();
            let mut lines = BufReader::new(read).lines();
            let mut seen = Vec::new();
            for _ in 0..7 {
                let request: Value =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                let data = match request["type"].as_str() {
                    Some("get_model_thinking_level") => serde_json::json!({"level":"low"}),
                    Some("resolve_path") => serde_json::json!({"status":"not_found","tried":[]}),
                    _ => Value::Null,
                };
                let response = serde_json::json!({"type":"response","id":request["id"],"success":true,"data":data});
                write
                    .write_all(format!("{response}\n").as_bytes())
                    .await
                    .unwrap();
                seen.push(request);
            }
            seen
        };
        let requests = async {
            let level = client.get_model_thinking_level("p", "m").await.unwrap();
            let path = client.resolve_path("/x").await.unwrap();
            client.continue_from_leaf().await.unwrap();
            client.peek_eval_cell("cell", Some(10)).await.unwrap();
            client.peek_eval_cell("cell", None).await.unwrap();
            client
                .get_effect_status("e", Some("/s.jsonl"))
                .await
                .unwrap();
            client.get_pending_inputs(None).await.unwrap();
            (level, path)
        };
        let ((level, path), seen) = tokio::join!(requests, serve);
        assert_eq!(level["level"], "low");
        assert_eq!(path["status"], "not_found");
        assert_eq!(seen[0]["modelId"], "m");
        assert_eq!(seen[1]["path"], "/x");
        assert_eq!(seen[2]["type"], "continue_from_leaf");
        assert_eq!(seen[3]["type"], "eval_cells.peek");
        assert_eq!(seen[3]["tailBytes"], 10);
        assert!(seen[4].get("tailBytes").is_none());
        assert_eq!(seen[5]["sessionPath"], "/s.jsonl");
        assert!(seen[6].get("knownClientMessageIds").is_none());
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn unsubscribe_stops_delivery_and_stopped_client_reports_transport_gone() {
        let (client_stream, _host) = tokio::net::UnixStream::pair().unwrap();
        let client = RpcClient::from_stream(client_stream, RpcClientOptions::default());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(0usize));
        let counter = seen.clone();
        let subscription = client.on_event(std::sync::Arc::new(move |_| {
            *counter
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) += 1;
        }));
        drop(subscription);
        client.stop().await;
        assert_eq!(
            *seen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            0
        );
        assert!(client.get_state().await.unwrap_err().is_transport_gone());
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn prompt_and_wait_propagates_a_refused_prompt_as_a_command_error() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (client_stream, host) = tokio::net::UnixStream::pair().unwrap();
        let client = RpcClient::from_stream(client_stream, RpcClientOptions::default());
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let serve = tokio::spawn(async move {
            let (read, mut write) = host.into_split();
            let mut lines = BufReader::new(read).lines();
            let request: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(request["type"], "prompt");
            let id = request["id"].as_str().unwrap().to_owned();
            write
                .write_all(format!("{}\n", serde_json::json!({"type":"agent_start"})).as_bytes())
                .await
                .unwrap();
            write.write_all(format!("{}\n",serde_json::json!({"type":"response","id":id,"success":false,"error":"prompt refused","errorCode":"busy"})).as_bytes()).await.unwrap();
            let _ = release_rx.await;
        });
        let error = client
            .prompt_and_wait("hi", None, std::time::Duration::from_secs(5))
            .await
            .unwrap_err();
        let _ = release_tx.send(());
        tokio::time::timeout(std::time::Duration::from_secs(5), serve)
            .await
            .expect("the peer task is released and joined")
            .unwrap();
        assert!(
            matches!(&error,RpcClientError::Command(command) if command.message=="prompt refused"&&command.error_code.as_deref()==Some("busy")),
            "unexpected error: {error:?}"
        );
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn prompt_and_wait_returns_the_events_up_to_settle_after_a_successful_response() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (client_stream, host) = tokio::net::UnixStream::pair().unwrap();
        let client = RpcClient::from_stream(client_stream, RpcClientOptions::default());
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let serve = tokio::spawn(async move {
            let (read, mut write) = host.into_split();
            let mut lines = BufReader::new(read).lines();
            let request: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let id = request["id"].as_str().unwrap().to_owned();
            write.write_all(format!("{}\n",serde_json::json!({"type":"response","id":id,"success":true,"data":{"disposition":"started"}})).as_bytes()).await.unwrap();
            write
                .write_all(format!("{}\n", serde_json::json!({"type":"agent_start"})).as_bytes())
                .await
                .unwrap();
            write
                .write_all(format!("{}\n", serde_json::json!({"type":"agent_settled"})).as_bytes())
                .await
                .unwrap();
            let _ = release_rx.await;
        });
        let events = client
            .prompt_and_wait("hi", None, std::time::Duration::from_secs(5))
            .await
            .unwrap();
        let _ = release_tx.send(());
        tokio::time::timeout(std::time::Duration::from_secs(5), serve)
            .await
            .expect("the peer task is released and joined")
            .unwrap();
        let kinds: Vec<&str> = events
            .iter()
            .map(|event| event["type"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(kinds, vec!["agent_start", "agent_settled"]);
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn prompt_and_wait_retains_events_that_arrive_before_a_settling_response() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (client_stream, host) = tokio::net::UnixStream::pair().unwrap();
        let client = RpcClient::from_stream(client_stream, RpcClientOptions::default());
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let serve = tokio::spawn(async move {
            let (read, mut write) = host.into_split();
            let mut lines = BufReader::new(read).lines();
            let request: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let id = request["id"].as_str().unwrap().to_owned();
            write
                .write_all(format!("{}\n", serde_json::json!({"type":"agent_start"})).as_bytes())
                .await
                .unwrap();
            write
                .write_all(format!("{}\n", serde_json::json!({"type":"agent_settled"})).as_bytes())
                .await
                .unwrap();
            write.write_all(format!("{}\n",serde_json::json!({"type":"response","id":id,"success":true,"data":{"disposition":"started"}})).as_bytes()).await.unwrap();
            write
                .write_all(format!("{}\n", serde_json::json!({"type":"agent_idle"})).as_bytes())
                .await
                .unwrap();
            let _ = release_rx.await;
        });
        let events = client
            .prompt_and_wait("hi", None, std::time::Duration::from_secs(5))
            .await
            .unwrap();
        let _ = release_tx.send(());
        tokio::time::timeout(std::time::Duration::from_secs(5), serve)
            .await
            .expect("the peer task is released and joined")
            .unwrap();
        let kinds: Vec<&str> = events
            .iter()
            .map(|event| event["type"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(
            kinds,
            vec!["agent_start", "agent_settled"],
            "pre-response events are retained and post-settle events are excluded"
        );
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn prompt_and_wait_delivers_classified_events_after_settlement_without_collecting_them() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (client_stream, host) = tokio::net::UnixStream::pair().unwrap();
        let client = RpcClient::from_stream(client_stream, RpcClientOptions::default());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = seen.clone();
        let _subscription = client.on_event(std::sync::Arc::new(move |event| {
            captured
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(event.clone())
        }));
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let serve = tokio::spawn(async move {
            let (read, mut write) = host.into_split();
            let mut lines = BufReader::new(read).lines();
            let request: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let id = request["id"].as_str().unwrap().to_owned();
            for record in [
                serde_json::json!({"type":"agent_settled"}),
                serde_json::json!({"type":"message_end"}),
                serde_json::json!({"type":"response","id":id,"success":true,"data":{"disposition":"started"}}),
            ] {
                write
                    .write_all(format!("{}\n", record).as_bytes())
                    .await
                    .unwrap();
            }
            let _ = release_rx.await;
        });
        let events = client
            .prompt_and_wait("hi", None, std::time::Duration::from_secs(5))
            .await
            .unwrap();
        let _ = release_tx.send(());
        tokio::time::timeout(std::time::Duration::from_secs(5), serve)
            .await
            .expect("the peer task is released and joined")
            .unwrap();
        let kinds: Vec<&str> = events
            .iter()
            .map(|event| event["type"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(kinds, vec!["agent_settled"]);
        let seen = seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let listened: Vec<&str> = seen
            .iter()
            .map(|event| event["type"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(listened, vec!["agent_settled", "message_end"]);
    }

    /// Two in-flight frames must stay intact when the socket buffer fills. Dropping the write
    /// permit on `WouldBlock` lets the second command append bytes into the first line.
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn two_concurrent_large_frames_are_not_interleaved() {
        use std::io::Write;
        use tokio::io::AsyncReadExt;
        let (client_stream, mut host) = tokio::net::UnixStream::pair().expect("socket pair");
        let mut std_client = client_stream.into_std().expect("std client");
        std_client.set_nonblocking(true).expect("nonblocking");
        let filler = [b'x'; 8192];
        let mut filled = 0usize;
        loop {
            match std_client.write(&filler) {
                Ok(0) => break,
                Ok(count) => filled += count,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("prefill failed: {error}"),
            }
        }
        assert!(
            filled > 0,
            "the send buffer must fill so the frame write hits WouldBlock"
        );
        let client_stream = tokio::net::UnixStream::from_std(std_client).expect("tokio client");
        let client = std::sync::Arc::new(RpcClient::from_stream(
            client_stream,
            RpcClientOptions::default(),
        ));
        let payload_a = "A".repeat(128 * 1024);
        let payload_b = "B".repeat(128 * 1024);
        let left = client.clone();
        let right = client.clone();
        let write_a = tokio::spawn(async move { left.set_session_name(&payload_a).await });
        let write_b = tokio::spawn(async move { right.set_session_name(&payload_b).await });
        let read = async {
            let mut collected = Vec::new();
            let mut tmp = [0u8; 4096];
            while collected.iter().filter(|byte| **byte == b'\n').count() < 2 {
                let count = host.read(&mut tmp).await.expect("read frame bytes");
                assert_ne!(count, 0, "peer closed before both frames arrived");
                collected.extend_from_slice(&tmp[..count]);
                tokio::task::yield_now().await;
            }
            collected
        };
        let (wrote_a, wrote_b, collected) = tokio::join!(write_a, write_b, read);
        wrote_a.expect("writer a").expect("frame a");
        wrote_b.expect("writer b").expect("frame b");
        let start = collected
            .iter()
            .position(|byte| *byte == b'{')
            .expect("json frame");
        let text = std::str::from_utf8(&collected[start..]).expect("frame utf8");
        let frames: Vec<&str> = text.split('\n').filter(|line| !line.is_empty()).collect();
        assert_eq!(frames.len(), 2, "two intact lines, got {text}");
        let mut names = Vec::new();
        for frame in frames {
            let value: Value = serde_json::from_str(frame)
                .unwrap_or_else(|error| panic!("interleaved frame: {error}: {frame}"));
            let name = value["name"].as_str().expect("name");
            let first = name.as_bytes().first().copied().expect("payload");
            assert!(
                name.bytes().all(|byte| byte == first),
                "mixed payload inside one frame"
            );
            names.push(first);
        }
        names.sort_unstable();
        assert_eq!(names, vec![b'A', b'B']);
    }
    /// A scripted host: answers each command with `reply(command)` and records every command it saw.
    #[cfg(unix)]
    fn scripted_host(
        reply: impl Fn(&Value) -> Value + Send + 'static,
    ) -> (RpcClient, std::sync::Arc<std::sync::Mutex<Vec<Value>>>) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (client_stream, host) = tokio::net::UnixStream::pair().unwrap();
        let client = RpcClient::from_stream(client_stream, RpcClientOptions::default());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = seen.clone();
        tokio::spawn(async move {
            let (read, mut write) = host.into_split();
            let mut lines = BufReader::new(read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let command: Value = serde_json::from_str(&line).unwrap();
                let mut response = reply(&command);
                response["type"] = "response".into();
                response["id"] = command["id"].clone();
                record.lock().unwrap().push(command);
                let text = format!("{response}\n");
                if write.write_all(text.as_bytes()).await.is_err() {
                    return;
                }
            }
        });
        (client, seen)
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn prompt_and_steer_return_the_hosts_disposition_and_refusals_keep_their_code() {
        let (client, seen) = scripted_host(|command| match command["message"].as_str() {
            Some("busy") => {
                serde_json::json!({"success":false,"error":"streaming","errorCode":"streaming"})
            }
            Some("old") => serde_json::json!({"success":true}),
            Some("steer") => serde_json::json!({"success":true,"data":{"disposition":"queued"}}),
            _ => serde_json::json!({"success":true,"data":{"disposition":"started"}}),
        });
        assert_eq!(
            client.prompt("go", serde_json::json!({})).await.unwrap(),
            PromptDisposition::Started
        );
        assert_eq!(
            client.prompt("old", serde_json::json!({})).await.unwrap(),
            PromptDisposition::Handled
        );
        let busy = client
            .prompt("busy", serde_json::json!({}))
            .await
            .unwrap_err();
        assert_eq!(busy.error_code(), Some("streaming"));
        assert_eq!(
            client
                .steer_with_disposition("steer", None, None)
                .await
                .unwrap(),
            QueuedInputDisposition::Queued
        );
        assert_eq!(seen.lock().unwrap()[3]["type"], "steer");
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn abort_strict_surfaces_a_refusal_that_abort_swallows() {
        let (client, seen) = scripted_host(
            |_| serde_json::json!({"success":false,"error":"abort_refused","errorCode":"abort_refused"}),
        );
        let refused = client.abort_strict().await.unwrap_err();
        assert_eq!(refused.error_code(), Some("abort_refused"));
        assert_eq!(seen.lock().unwrap()[0]["type"], "abort");
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn list_sessions_sends_observe_and_returns_the_rows() {
        let (client, seen) = scripted_host(
            |_| serde_json::json!({"success":true,"data":{"sessions":[{"sessionId":"rpc-1"}]}}),
        );
        let rows = client
            .list_sessions(ListSessionsOptions {
                observe: Some(true),
                include_workers: None,
            })
            .await
            .unwrap();
        assert_eq!(rows, vec![serde_json::json!({"sessionId":"rpc-1"})]);
        client
            .list_sessions(ListSessionsOptions::default())
            .await
            .unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0]["observe"], true);
        assert!(seen[0].get("include_workers").is_none());
        assert!(seen[1].get("observe").is_none());
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn unload_session_returns_a_refusal_as_an_answer_and_needs_a_session() {
        let (client, seen) = scripted_host(
            |_| serde_json::json!({"success":true,"data":{"outcome":"refused","reason":"turn_active"}}),
        );
        assert!(
            client
                .unload_session(None, serde_json::json!({}))
                .await
                .is_err()
        );
        let answer = client
            .unload_session(Some("rpc-1"), serde_json::json!({"force": true}))
            .await
            .unwrap();
        assert_eq!(answer["outcome"], "refused");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0]["type"], "unload_session");
        assert_eq!(seen[0]["sessionId"], "rpc-1");
        assert_eq!(seen[0]["force"], true);
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn detach_connection_asks_only_a_capable_host() {
        let capable = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = capable.clone();
        let (client, seen) = scripted_host(move |command| match command["type"].as_str() {
            Some("get_protocol_info") => {
                let capabilities = if flag.load(std::sync::atomic::Ordering::SeqCst) {
                    serde_json::json!(["detach_connection"])
                } else {
                    serde_json::json!([])
                };
                serde_json::json!({"success":true,"data":{"capabilities":capabilities}})
            }
            _ => serde_json::json!({"success":true,"data":{"deferred":["s1",7]}}),
        });
        assert_eq!(
            client.detach_connection().await.unwrap(),
            DetachConnectionOutcome::Unsupported
        );
        capable.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            client.detach_connection().await.unwrap(),
            DetachConnectionOutcome::Detached {
                deferred: vec!["s1".into()]
            }
        );
        let kinds: Vec<Value> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|c| c["type"].clone())
            .collect();
        assert_eq!(
            kinds,
            vec![
                serde_json::json!("get_protocol_info"),
                serde_json::json!("get_protocol_info"),
                serde_json::json!("detach_connection")
            ]
        );
    }
}
