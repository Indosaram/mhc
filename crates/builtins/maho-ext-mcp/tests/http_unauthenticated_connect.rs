//! A header-less HTTP server that never challenges connects with the plain handshake; only a real 401
//! leaves the connection waiting for OAuth (upstream SDK `_commonHeaders` sends a token only when one exists).
use axum::{
    Json, Router,
    http::StatusCode,
    response::{
        IntoResponse,
        sse::{Event, Sse},
    },
    routing::{get, post},
};
use maho_ext_mcp::{
    auth::context::resolve_server_auth,
    config::normalize_server,
    connection::{ServerConnection, ServerConnectionState},
    health::McpHealthState,
    log::McpLogger,
};
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{broadcast, mpsc};

#[derive(Clone, Copy, PartialEq)]
enum Reply {
    Open,
    Unauthorized,
    InsufficientScope,
}

struct Fixture {
    url: String,
    wire: mpsc::UnboundedReceiver<String>,
    seen: Vec<String>,
    stop: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl Fixture {
    /// Waits for the server to receive `method`, keeping everything it received on the way.
    async fn received(&mut self, method: &str) -> bool {
        if self.seen.iter().any(|seen| seen == method) {
            return true;
        }
        let wait = async {
            while let Some(seen) = self.wire.recv().await {
                self.seen.push(seen.clone());
                if seen == method {
                    return true;
                }
            }
            false
        };
        tokio::time::timeout(Duration::from_secs(5), wait)
            .await
            .unwrap_or(false)
    }

    async fn stop(self) {
        self.stop.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), self.task)
            .await
            .unwrap()
            .unwrap();
    }
}

fn rejection(reply: Reply) -> Option<axum::response::Response> {
    match reply {
        Reply::Open => None,
        Reply::Unauthorized => Some(
            (
                StatusCode::UNAUTHORIZED,
                [("www-authenticate", "Bearer realm=\"mcp\"")],
            )
                .into_response(),
        ),
        Reply::InsufficientScope => Some(
            (
                StatusCode::FORBIDDEN,
                [(
                    "www-authenticate",
                    "Bearer error=\"insufficient_scope\", scope=\"mcp:write\"",
                )],
            )
                .into_response(),
        ),
    }
}

fn result_for(method: &str) -> Value {
    match method {
        "initialize" => {
            json!({"protocolVersion":"2025-03-26","capabilities":{},"serverInfo":{"name":"open","version":"1"}})
        }
        _ => json!({}),
    }
}

async fn serve(app: Router, wire: mpsc::UnboundedReceiver<String>, path: &str) -> Fixture {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });
    Fixture {
        url: format!("http://{address}{path}"),
        wire,
        seen: Vec::new(),
        stop,
        task,
    }
}

/// Streamable HTTP: discovery is unknown (legacy era); `reply` decides every other POST. The GET
/// notification stream is recorded as `GET` and answered 405, so the client stops it.
async fn streamable(reply: Reply) -> Fixture {
    let (tx, wire) = mpsc::unbounded_channel();
    let posts = tx.clone();
    let app = Router::new().route(
        "/mcp",
        post(move |Json(request): Json<Value>| {
            let posts = posts.clone();
            async move {
                let method = request["method"].as_str().unwrap_or_default().to_owned();
                let _ = posts.send(method.clone());
                if method == "server/discover" {
                    return Json(json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32601,"message":"Method not found"}})).into_response();
                }
                if let Some(rejection) = rejection(reply) {
                    return rejection;
                }
                if request.get("id").is_none() {
                    return StatusCode::ACCEPTED.into_response();
                }
                Json(json!({"jsonrpc":"2.0","id":request["id"],"result":result_for(&method)}))
                    .into_response()
            }
        })
        .get(move || {
            let _ = tx.send("GET".to_owned());
            async { StatusCode::METHOD_NOT_ALLOWED }
        }),
    );
    serve(app, wire, "/mcp").await
}

/// Legacy SSE: `GET /events` opens the stream (or is rejected by `reply`) and names `/rpc`, whose
/// replies arrive on the stream.
async fn legacy_sse(reply: Reply) -> Fixture {
    let (tx, wire) = mpsc::unbounded_channel();
    let (stream, _) = broadcast::channel::<String>(16);
    let posts = tx.clone();
    let replies = stream.clone();
    let app = Router::new()
        .route(
            "/events",
            get(move || {
                let _ = tx.send("GET".to_owned());
                let rx = stream.subscribe();
                async move {
                    if let Some(rejection) = rejection(reply) {
                        return rejection;
                    }
                    let events =
                        futures::stream::unfold((true, rx), |(first, mut rx)| async move {
                            let event = if first {
                                Event::default().event("endpoint").data("/rpc")
                            } else {
                                Event::default()
                                    .event("message")
                                    .data(rx.recv().await.ok()?)
                            };
                            Some((Ok::<_, Infallible>(event), (false, rx)))
                        });
                    Sse::new(events).into_response()
                }
            }),
        )
        .route(
            "/rpc",
            post(move |Json(request): Json<Value>| {
                let posts = posts.clone();
                let replies = replies.clone();
                async move {
                    let method = request["method"].as_str().unwrap_or_default().to_owned();
                    let _ = posts.send(method.clone());
                    if request.get("id").is_some() {
                        let _ = replies.send(
                            json!({"jsonrpc":"2.0","id":request["id"],"result":result_for(&method)})
                                .to_string(),
                        );
                    }
                    StatusCode::ACCEPTED
                }
            }),
        );
    serve(app, wire, "/events").await
}

/// A server declared with only a url, wired like the service wires it: the default auth mode attaches
/// an OAuth manager that has no stored token. `sse` is the skill `type: "sse"` legacy transport.
fn url_only_connection(url: &str, sse: bool, root: &std::path::Path) -> Arc<ServerConnection> {
    let mut config = normalize_server(
        serde_json::from_value(json!({"url": url, "connectTimeoutMs": 2000})).unwrap(),
    );
    config.enabled = Some(true);
    config.skill_sse = sse;
    let plan = resolve_server_auth("open", &config, root, None, reqwest::Client::new());
    let connection = ServerConnection::new(
        "open",
        config,
        None,
        Arc::new(Mutex::new(McpLogger::new("open", root, None).unwrap())),
    );
    connection.set_auth(
        plan.refresh
            .expect("a url-only server gets an OAuth manager"),
    );
    connection
}

async fn connect(fixture: &Fixture, sse: bool, root: &std::path::Path) -> Arc<ServerConnection> {
    let connection = url_only_connection(&fixture.url, sse, root);
    let _ = McpHealthState::default()
        .ensure_connection(&connection)
        .await;
    connection
}

#[tokio::test]
async fn a_url_only_server_without_a_challenge_connects_with_initialize() {
    let mut fixture = streamable(Reply::Open).await;
    let root = tempfile::tempdir().unwrap();
    let connection = connect(&fixture, false, root.path()).await;
    assert_eq!(connection.state(), ServerConnectionState::Connected);
    assert!(fixture.received("initialize").await, "{:?}", fixture.seen);
    connection.dispose().await.unwrap();
    fixture.stop().await;
}

#[tokio::test]
async fn a_url_only_server_opens_its_notification_stream_without_a_token() {
    let mut fixture = streamable(Reply::Open).await;
    let root = tempfile::tempdir().unwrap();
    let connection = connect(&fixture, false, root.path()).await;
    assert_eq!(connection.state(), ServerConnectionState::Connected);
    assert!(fixture.received("GET").await, "{:?}", fixture.seen);
    connection.dispose().await.unwrap();
    fixture.stop().await;
}

#[tokio::test]
async fn a_url_only_server_that_answers_401_needs_auth() {
    let mut fixture = streamable(Reply::Unauthorized).await;
    let root = tempfile::tempdir().unwrap();
    let connection = connect(&fixture, false, root.path()).await;
    assert_eq!(connection.state(), ServerConnectionState::NeedsAuth);
    assert!(fixture.received("initialize").await, "{:?}", fixture.seen);
    connection.dispose().await.unwrap();
    fixture.stop().await;
}

#[tokio::test]
async fn a_url_only_server_that_answers_403_insufficient_scope_needs_auth() {
    let mut fixture = streamable(Reply::InsufficientScope).await;
    let root = tempfile::tempdir().unwrap();
    let connection = connect(&fixture, false, root.path()).await;
    assert_eq!(connection.state(), ServerConnectionState::NeedsAuth);
    assert!(fixture.received("initialize").await, "{:?}", fixture.seen);
    connection.dispose().await.unwrap();
    fixture.stop().await;
}

#[tokio::test]
async fn a_url_only_legacy_sse_server_connects_without_a_token() {
    let mut fixture = legacy_sse(Reply::Open).await;
    let root = tempfile::tempdir().unwrap();
    let connection = connect(&fixture, true, root.path()).await;
    assert_eq!(connection.state(), ServerConnectionState::Connected);
    assert!(fixture.received("initialize").await, "{:?}", fixture.seen);
    connection.dispose().await.unwrap();
    fixture.stop().await;
}

#[tokio::test]
async fn a_url_only_legacy_sse_server_that_answers_401_needs_auth() {
    let mut fixture = legacy_sse(Reply::Unauthorized).await;
    let root = tempfile::tempdir().unwrap();
    let connection = connect(&fixture, true, root.path()).await;
    assert_eq!(connection.state(), ServerConnectionState::NeedsAuth);
    assert!(fixture.received("GET").await, "{:?}", fixture.seen);
    connection.dispose().await.unwrap();
    fixture.stop().await;
}
