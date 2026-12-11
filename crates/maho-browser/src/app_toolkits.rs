//! App-hosted toolkits: a desktop app hosting mhc sessions offers toolkits it serves itself
//! (session context `omo_toolkits`). Eval cells acquire one with the `omo_desktop_toolkit` tool;
//! mhc asks the app through the `omo.toolkit.request` event and the app answers with the
//! `omo.toolkit.grant` RPC (a loopback endpoint plus the path of a token file). An offered
//! `thread` toolkit is acquired in the background at session start and its MCP tools are
//! registered as `desktop_<name>`.
//!
//! Clean-room (method C) implementation of `docs/cleanroom/specs/tool-integrations.md` section 6.
//! Event, RPC, tool, context-key names and the `desktop_` prefix are interface facts kept
//! verbatim.
use maho_ext_api::{
    AbortSignal, EventKind, EventResult, Extension, ExtensionApi, ExtensionEvent, ToolCall,
    ToolContent, ToolDefinition, ToolError, ToolExecutionMode, ToolExposure, ToolResult,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::{oneshot, watch};

pub const TOOL_NAME: &str = "omo_desktop_toolkit";
pub const REQUEST_EVENT: &str = "omo.toolkit.request";
pub const GRANT_RPC: &str = "omo.toolkit.grant";
pub const CONTEXT_KEY: &str = "omo_toolkits";
pub const TOOL_PREFIX: &str = "desktop_";
pub const THREAD_TOOLKIT: &str = "thread";
/// How long an acquire waits for the app's answer.
pub const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(20);
/// How long connecting to a granted toolkit endpoint may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long connecting to the thread toolkit and listing its tools may take.
pub const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the first real turn waits for the session-start attempt.
pub const FIRST_TURN_WAIT: Duration = Duration::from_secs(30);
/// Turns to wait before each background retry of the thread toolkit (the last gap repeats).
const RETRY_GAPS: [u32; 3] = [2, 3, 5];
const RPC_EVENT_CHANNEL: &str = "senpi:extension-rpc-event";
const MCP_PROTOCOL_VERSION: &str = "2025-06-18";
const MAX_LIST_PAGES: usize = 100;

const DESCRIPTION: &str = "Acquire a toolkit served by the desktop app hosting this session (eval cells only). op \"acquire\" with `toolkit` returns {ok, grant: {endpoint, tokenFile}} or {ok: false, reason}.";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The offered toolkit names: trimmed, empty entries dropped, duplicates collapsed.
pub fn parse_offer(value: Option<&str>) -> Vec<String> {
    let mut offer: Vec<String> = Vec::new();
    for name in value.unwrap_or_default().split(',').map(str::trim) {
        if !name.is_empty() && !offer.iter().any(|known| known == name) {
            offer.push(name.to_owned());
        }
    }
    offer
}

/// Where a granted toolkit is served.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grant {
    pub endpoint: String,
    pub token_file: PathBuf,
}

/// A grant is valid only for a plain-HTTP loopback endpoint and an absolute token file path.
pub fn validate_grant(value: &Value) -> Option<Grant> {
    let endpoint = value.get("endpoint")?.as_str()?;
    let token_file = PathBuf::from(value.get("tokenFile")?.as_str()?);
    let url = url::Url::parse(endpoint).ok()?;
    let loopback = url.scheme() == "http"
        && url.host_str() == Some("127.0.0.1")
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none_or(str::is_empty);
    (loopback && token_file.is_absolute()).then(|| Grant {
        endpoint: endpoint.to_owned(),
        token_file,
    })
}

type Settlement = Result<Grant, String>;
pub type Publish = Arc<dyn Fn(&Value) + Send + Sync>;

struct BrokerInner {
    offer: Vec<String>,
    pending: Mutex<HashMap<String, oneshot::Sender<Settlement>>>,
    publish: Publish,
    timeout: Duration,
    counter: AtomicU64,
}

/// Pending toolkit requests of one session.
#[derive(Clone)]
pub struct ToolkitBroker {
    inner: Arc<BrokerInner>,
}

fn refusal(reason: &str) -> Value {
    json!({"ok": false, "reason": reason})
}

impl ToolkitBroker {
    pub fn new(offer: Vec<String>, publish: Publish, timeout: Duration) -> Self {
        Self {
            inner: Arc::new(BrokerInner {
                offer,
                pending: Mutex::new(HashMap::new()),
                publish,
                timeout,
                counter: AtomicU64::new(0),
            }),
        }
    }

    pub fn offers(&self, toolkit: &str) -> bool {
        self.inner.offer.iter().any(|name| name == toolkit)
    }

    fn next_request_id(&self) -> String {
        let count = self.inner.counter.fetch_add(1, Ordering::SeqCst);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        format!("{:x}-{nanos:x}-{count}", std::process::id())
    }

    /// Asks the app for `toolkit` and waits for its answer, `cancelled`, or the timeout.
    pub async fn request(&self, toolkit: &str, cancelled: impl Future<Output = ()>) -> Settlement {
        let id = self.next_request_id();
        let (sender, receiver) = oneshot::channel();
        lock(&self.inner.pending).insert(id.clone(), sender);
        (self.inner.publish)(&json!({"requestId": id, "toolkit": toolkit}));
        let outcome = tokio::select! {
            settled = receiver => settled.unwrap_or_else(|_| Err("cancelled".to_owned())),
            () = cancelled => Err("cancelled".to_owned()),
            () = tokio::time::sleep(self.inner.timeout) => Err("timeout".to_owned()),
        };
        lock(&self.inner.pending).remove(&id);
        outcome
    }

    /// The `omo_desktop_toolkit` reply for one call.
    pub async fn acquire(&self, params: &Value, cancelled: impl Future<Output = ()>) -> Value {
        let toolkit = params
            .get("toolkit")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|toolkit| !toolkit.is_empty());
        let toolkit = match (params.get("op").and_then(Value::as_str), toolkit) {
            (Some("acquire"), Some(toolkit)) => toolkit,
            _ => return refusal("invalid_request"),
        };
        if !self.offers(toolkit) {
            return refusal("unavailable");
        }
        match self.request(toolkit, cancelled).await {
            Ok(grant) => json!({
                "ok": true,
                "grant": {"endpoint": grant.endpoint, "tokenFile": grant.token_file},
            }),
            Err(reason) => refusal(&reason),
        }
    }

    /// Settles a pending request from the `omo.toolkit.grant` RPC.
    pub fn grant(&self, params: &Value) -> Value {
        let sender = params
            .get("requestId")
            .and_then(Value::as_str)
            .and_then(|id| lock(&self.inner.pending).remove(id));
        let Some(sender) = sender else {
            return json!({"accepted": false});
        };
        let settlement = match params.get("grant") {
            Some(grant) => validate_grant(grant).ok_or_else(|| "invalid_grant".to_owned()),
            None => Err(params
                .pointer("/refusal/reason")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|reason| !reason.is_empty())
                .unwrap_or("invalid_grant")
                .to_owned()),
        };
        json!({"accepted": sender.send(settlement).is_ok()})
    }
}

fn json_reply(value: Value) -> ToolResult {
    ToolResult {
        content: vec![ToolContent::text(value.to_string())],
        details: Some(value),
        structured_content: None,
        is_error: None,
    }
}

/// The eval-only `omo_desktop_toolkit` tool.
pub fn tool_definition(broker: &ToolkitBroker) -> ToolDefinition {
    let broker = broker.clone();
    let mut definition = ToolDefinition::new(
        TOOL_NAME,
        DESCRIPTION,
        json!({
            "type": "object",
            "properties": {
                "op": {"type": "string", "enum": ["acquire"]},
                "toolkit": {"type": "string"}
            },
            "required": ["op", "toolkit"]
        }),
        Arc::new(move |call: ToolCall<'_>| {
            let broker = broker.clone();
            let params = call.params.clone();
            let signal = call.signal.clone();
            Box::pin(async move {
                let value = broker.acquire(&params, signal.cancelled()).await;
                Ok::<ToolResult, ToolError>(json_reply(value))
            })
        }),
    );
    definition.exposure = Some(ToolExposure::Eval);
    definition.execution_mode = Some(ToolExecutionMode::Parallel);
    definition.permission_parser = Some(Arc::new(|_params: &Value, _cwd: &Path| Vec::new()));
    definition
}

/// A minimal MCP Streamable-HTTP client authenticated with a grant's bearer token.
pub struct McpClient {
    http: reqwest::Client,
    endpoint: String,
    token: String,
    session: Mutex<Option<String>>,
    next_id: AtomicU64,
}

fn sse_messages(body: &str) -> Vec<Value> {
    let mut messages = Vec::new();
    let mut data = String::new();
    for line in body.lines().chain(std::iter::once("")) {
        if let Some(chunk) = line.strip_prefix("data:") {
            data.push_str(chunk.trim_start());
        } else if line.is_empty() && !data.is_empty() {
            if let Ok(message) = serde_json::from_str(&data) {
                messages.push(message);
            }
            data.clear();
        }
    }
    messages
}

impl McpClient {
    pub async fn connect(grant: &Grant) -> Result<Self, String> {
        let token = std::fs::read_to_string(&grant.token_file)
            .map_err(|error| format!("cannot read {}: {error}", grant.token_file.display()))?
            .trim()
            .to_owned();
        let http = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
            .map_err(|error| error.to_string())?;
        let client = Self {
            http,
            endpoint: grant.endpoint.clone(),
            token,
            session: Mutex::new(None),
            next_id: AtomicU64::new(0),
        };
        client
            .request(
                "initialize",
                json!({
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {"name": "mhc", "version": env!("CARGO_PKG_VERSION")},
                }),
            )
            .await?;
        client
            .post(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await?;
        Ok(client)
    }

    async fn post(&self, body: &Value) -> Result<reqwest::Response, String> {
        use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
        let mut request = self
            .http
            .post(&self.endpoint)
            .header(AUTHORIZATION, format!("Bearer {}", self.token))
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, text/event-stream")
            .header("MCP-Protocol-Version", MCP_PROTOCOL_VERSION)
            .body(body.to_string());
        if let Some(session) = lock(&self.session).clone() {
            request = request.header("Mcp-Session-Id", session);
        }
        let response = request.send().await.map_err(|error| error.to_string())?;
        if let Some(session) = response
            .headers()
            .get("mcp-session-id")
            .and_then(|value| value.to_str().ok())
        {
            *lock(&self.session) = Some(session.to_owned());
        }
        if !response.status().is_success() {
            return Err(format!("the toolkit answered HTTP {}", response.status()));
        }
        Ok(response)
    }

    pub async fn request(&self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let response = self
            .post(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await?;
        let stream = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|kind| kind.starts_with("text/event-stream"));
        let body = response.text().await.map_err(|error| error.to_string())?;
        let message = if stream {
            sse_messages(&body)
                .into_iter()
                .find(|message| message.get("id").and_then(Value::as_u64) == Some(id))
        } else {
            serde_json::from_str::<Value>(&body).ok()
        };
        let message = message.ok_or_else(|| format!("{method}: no response from the toolkit"))?;
        if let Some(error) = message.get("error") {
            return Err(format!(
                "{method} failed: {}",
                error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error")
            ));
        }
        Ok(message.get("result").cloned().unwrap_or(Value::Null))
    }

    /// Every tool descriptor, following `nextCursor`.
    pub async fn list_tools(&self) -> Result<Vec<Value>, String> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_LIST_PAGES {
            let params = match &cursor {
                Some(cursor) => json!({"cursor": cursor}),
                None => json!({}),
            };
            let page = self.request("tools/list", params).await?;
            if let Some(listed) = page.get("tools").and_then(Value::as_array) {
                tools.extend(listed.iter().cloned());
            }
            cursor = page
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|next| !next.is_empty())
                .map(str::to_owned);
            if cursor.is_none() {
                break;
            }
        }
        Ok(tools)
    }
}

fn valid_tool_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// Maps an MCP `tools/call` result to a tool result.
pub fn map_call_result(result: &Value) -> ToolResult {
    let mut content: Vec<ToolContent> = result
        .get("content")
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .map(|block| match block.get("type").and_then(Value::as_str) {
                    Some("text") => ToolContent::text(
                        block
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or_default(),
                    ),
                    Some("image") => ToolContent::Image {
                        data: block
                            .get("data")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        mime_type: block
                            .get("mimeType")
                            .and_then(Value::as_str)
                            .unwrap_or("image/png")
                            .to_owned(),
                    },
                    _ => ToolContent::text(block.to_string()),
                })
                .collect()
        })
        .unwrap_or_default();
    let structured = result.get("structuredContent").cloned();
    if content.is_empty()
        && let Some(structured) = &structured
    {
        content.push(ToolContent::text(structured.to_string()));
    }
    ToolResult {
        content,
        details: None,
        structured_content: structured,
        is_error: (result.get("isError").and_then(Value::as_bool) == Some(true)).then_some(true),
    }
}

async fn call_remote(
    client: Arc<McpClient>,
    name: String,
    arguments: Value,
    signal: AbortSignal,
) -> Result<ToolResult, ToolError> {
    let call = client.request("tools/call", json!({"name": name, "arguments": arguments}));
    let result = tokio::select! {
        result = call => result.map_err(ToolError::Message)?,
        () = signal.cancelled() => return Err(ToolError::Aborted),
    };
    Ok(map_call_result(&result))
}

/// `desktop_<name>` for a valid descriptor (name fits the tool-name pattern, object input schema).
pub fn remote_tool_definition(
    client: &Arc<McpClient>,
    descriptor: &Value,
) -> Option<ToolDefinition> {
    let name = descriptor.get("name")?.as_str()?;
    let full_name = format!("{TOOL_PREFIX}{name}");
    let schema = descriptor.get("inputSchema")?;
    if !valid_tool_name(&full_name) || schema.get("type").and_then(Value::as_str) != Some("object")
    {
        return None;
    }
    let description = descriptor
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("A tool served by the desktop app hosting this session.");
    let client = Arc::clone(client);
    let remote = name.to_owned();
    let mut definition = ToolDefinition::new(
        &full_name,
        description,
        schema.clone(),
        Arc::new(move |call: ToolCall<'_>| {
            Box::pin(call_remote(
                Arc::clone(&client),
                remote.clone(),
                call.params.clone(),
                call.signal.clone(),
            ))
        }),
    );
    if let Some(title) = descriptor.get("title").and_then(Value::as_str) {
        title.clone_into(&mut definition.label);
    }
    Some(definition)
}

/// Registers one tool for the session.
pub type ToolRegistrar = Arc<dyn Fn(ToolDefinition) -> Result<(), String> + Send + Sync>;
/// Whether a tool name is already registered by anything.
pub type ToolTaken = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// When the next background retry runs, counted in agent turns.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RetrySchedule {
    failures: usize,
    turns_left: Option<u32>,
}

impl RetrySchedule {
    pub fn on_failure(&mut self) {
        let gap = RETRY_GAPS[self.failures.min(RETRY_GAPS.len() - 1)];
        self.failures += 1;
        self.turns_left = Some(gap);
    }

    /// Counts one turn; true when a retry is due before it.
    pub fn on_turn(&mut self) -> bool {
        match self.turns_left {
            Some(left) if left <= 1 => {
                self.turns_left = None;
                true
            }
            Some(left) => {
                self.turns_left = Some(left - 1);
                false
            }
            None => false,
        }
    }
}

#[derive(Default)]
struct Discovery {
    first_turn_seen: bool,
    initial: Option<watch::Receiver<bool>>,
    registered: bool,
    running: bool,
    schedule: RetrySchedule,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

/// Time limits of thread toolkit discovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiscoveryLimits {
    /// Connecting to the granted endpoint and listing its tools.
    pub discovery: Duration,
    /// The first real turn's wait for the session-start attempt.
    pub first_turn: Duration,
}

impl Default for DiscoveryLimits {
    fn default() -> Self {
        Self {
            discovery: DISCOVERY_TIMEOUT,
            first_turn: FIRST_TURN_WAIT,
        }
    }
}

/// Background discovery of the `thread` toolkit's tools.
pub struct ThreadToolkit {
    broker: ToolkitBroker,
    register: ToolRegistrar,
    taken: ToolTaken,
    limits: DiscoveryLimits,
    state: Mutex<Discovery>,
    shutdown: watch::Sender<bool>,
}

impl ThreadToolkit {
    pub fn new(
        broker: ToolkitBroker,
        register: ToolRegistrar,
        taken: ToolTaken,
        limits: DiscoveryLimits,
    ) -> Arc<Self> {
        Arc::new(Self {
            broker,
            register,
            taken,
            limits,
            state: Mutex::new(Discovery::default()),
            shutdown: watch::channel(false).0,
        })
    }

    /// Starts the session-start attempt that the first real turn waits for.
    pub fn start(self: &Arc<Self>) {
        let done = self.spawn_attempt();
        lock(&self.state).initial = done;
    }

    fn spawn_attempt(self: &Arc<Self>) -> Option<watch::Receiver<bool>> {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            maho_ext_api::diagnostic("desktop toolkits: no async runtime for the thread toolkit");
            return None;
        };
        let (done_sender, done) = watch::channel(false);
        let this = Arc::clone(self);
        let mut state = lock(&self.state);
        state.running = true;
        state.tasks.retain(|task| !task.is_finished());
        state.tasks.push(runtime.spawn(async move {
            this.attempt().await;
            let _ = done_sender.send(true);
        }));
        Some(done)
    }

    async fn attempt(&self) {
        let mut shutdown = self.shutdown.subscribe();
        let cancelled = async move {
            let _ = shutdown.wait_for(|stopped| *stopped).await;
        };
        let outcome = match self.broker.request(THREAD_TOOLKIT, cancelled).await {
            Ok(grant) => tokio::time::timeout(self.limits.discovery, self.discover(&grant))
                .await
                .unwrap_or_else(|_| {
                    Err(format!(
                        "the toolkit did not list its tools within {}s",
                        self.limits.discovery.as_secs_f64()
                    ))
                }),
            Err(reason) => Err(format!("the app did not grant it ({reason})")),
        };
        let mut state = lock(&self.state);
        state.running = false;
        match outcome {
            Ok(_) => state.registered = true,
            Err(error) => {
                maho_ext_api::diagnostic(&format!(
                    "desktop toolkits: thread toolkit unavailable: {error}"
                ));
                state.schedule.on_failure();
            }
        }
    }

    async fn discover(&self, grant: &Grant) -> Result<usize, String> {
        let client = Arc::new(McpClient::connect(grant).await?);
        let mut registered = 0;
        for descriptor in client.list_tools().await? {
            let Some(definition) = remote_tool_definition(&client, &descriptor) else {
                maho_ext_api::diagnostic(&format!(
                    "desktop toolkits: skipped an invalid tool descriptor: {descriptor}"
                ));
                continue;
            };
            if (self.taken)(&definition.name) {
                maho_ext_api::diagnostic(&format!(
                    "desktop toolkits: {} is already registered; keeping the existing tool",
                    definition.name
                ));
                continue;
            }
            match (self.register)(definition) {
                Ok(()) => registered += 1,
                Err(error) => maho_ext_api::diagnostic(&format!("desktop toolkits: {error}")),
            }
        }
        Ok(registered)
    }

    /// Before a real (non-preview) agent turn: the first waits for the session-start attempt (at
    /// most `limits.first_turn`; the attempt goes on in the background); later ones start a due
    /// retry in the background without waiting.
    pub async fn before_turn(self: &Arc<Self>) {
        let initial = {
            let mut state = lock(&self.state);
            if state.first_turn_seen {
                None
            } else {
                state.first_turn_seen = true;
                Some(state.initial.take())
            }
        };
        if let Some(initial) = initial {
            if let Some(mut done) = initial {
                let waited = tokio::time::timeout(
                    self.limits.first_turn,
                    done.wait_for(|finished| *finished),
                )
                .await
                .is_ok();
                if !waited {
                    maho_ext_api::diagnostic(
                        "desktop toolkits: the thread toolkit is still loading; this turn starts without it",
                    );
                }
            }
            return;
        }
        let due = {
            let mut state = lock(&self.state);
            !state.registered && !state.running && state.schedule.on_turn()
        };
        if due {
            self.spawn_attempt();
        }
    }

    /// Aborts any running attempt.
    pub fn shutdown(&self) {
        let _ = self.shutdown.send(true);
        for task in lock(&self.state).tasks.drain(..) {
            task.abort();
        }
    }
}

/// The `app-toolkits` extension.
#[derive(Clone, Debug)]
pub struct AppToolkitsExtension {
    pub timeout: Duration,
}

impl Default for AppToolkitsExtension {
    fn default() -> Self {
        Self {
            timeout: ACQUIRE_TIMEOUT,
        }
    }
}

impl Extension for AppToolkitsExtension {
    fn register(&self, api: &mut ExtensionApi) {
        let offer = parse_offer(
            api.profile
                .session_context
                .get(CONTEXT_KEY)
                .map(String::as_str),
        );
        let events = api.events.clone();
        let broker = ToolkitBroker::new(
            offer,
            Arc::new(move |data: &Value| {
                let event = json!({"name": REQUEST_EVENT, "data": data});
                if let Err(error) = events.try_emit(RPC_EVENT_CHANNEL, &event) {
                    maho_ext_api::diagnostic(&format!("{REQUEST_EVENT}: {}", error.message));
                }
            }),
            self.timeout,
        );
        if let Err(error) = api.try_register_tool(tool_definition(&broker)) {
            maho_ext_api::diagnostic(&format!("{TOOL_NAME}: {}", error.message));
        }
        let grants = broker.clone();
        if let Err(error) = api.rpc_handle(
            GRANT_RPC,
            Arc::new(move |params| {
                let answer = grants.grant(&params);
                Box::pin(async move { Ok(answer) })
            }),
        ) {
            maho_ext_api::diagnostic(&format!("{GRANT_RPC}: {}", error.message));
        }
        if !broker.offers(THREAD_TOOLKIT) {
            return;
        }
        let retained = Mutex::new(ExtensionApi::new(
            api.registered.clone(),
            api.profile.clone(),
            api.events.clone(),
            api.runtime.clone(),
        ));
        let runtime = api.runtime.clone();
        let thread = ThreadToolkit::new(
            broker,
            Arc::new(move |definition| {
                lock(&retained)
                    .try_register_tool(definition)
                    .map_err(|error| error.message)
            }),
            Arc::new(move |name: &str| runtime.live_tool_definition(name).is_some()),
            DiscoveryLimits::default(),
        );
        let starter = Arc::clone(&thread);
        api.on(
            EventKind::SessionStart,
            Arc::new(move |event, _ctx| {
                let sizes_only =
                    matches!(event, ExtensionEvent::SessionStart(start) if start.sizes_only);
                if !sizes_only {
                    starter.start();
                }
                Box::pin(async { Ok(EventResult::None) })
            }),
        );
        let turns = Arc::clone(&thread);
        api.on(
            EventKind::BeforeAgentStart,
            Arc::new(move |event, _ctx| {
                let real_turn =
                    matches!(event, ExtensionEvent::BeforeAgentStart(start) if !start.preview);
                let thread = Arc::clone(&turns);
                Box::pin(async move {
                    if real_turn {
                        thread.before_turn().await;
                    }
                    Ok(EventResult::None)
                })
            }),
        );
        api.on(
            EventKind::SessionShutdown,
            Arc::new(move |_event, _ctx| {
                thread.shutdown();
                Box::pin(async { Ok(EventResult::None) })
            }),
        );
    }
}

#[cfg(test)]
#[path = "app_toolkits_tests.rs"]
mod tests;
