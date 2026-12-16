//! A header-less HTTP server that never challenges connects with the plain handshake; only a real 401
//! leaves the connection waiting for OAuth (upstream SDK `_commonHeaders` sends a token only when one exists).
use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::post};
use maho_ext_mcp::{
    auth::context::resolve_server_auth,
    config::normalize_server,
    connection::{ServerConnection, ServerConnectionState},
    health::McpHealthState,
    log::McpLogger,
};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

async fn fixture(
    challenge: bool,
) -> (
    String,
    Arc<Mutex<Vec<String>>>,
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
) {
    let methods = Arc::new(Mutex::new(Vec::new()));
    let observed = methods.clone();
    let app = Router::new().route(
        "/mcp",
        post(move |Json(request): Json<Value>| {
            let observed = observed.clone();
            async move {
                let method = request["method"].as_str().unwrap_or_default().to_owned();
                observed.lock().unwrap().push(method.clone());
                if challenge && method != "server/discover" {
                    return (
                        StatusCode::UNAUTHORIZED,
                        [("www-authenticate", "Bearer realm=\"mcp\"")],
                    )
                        .into_response();
                }
                if request.get("id").is_none() {
                    return StatusCode::ACCEPTED.into_response();
                }
                if method == "server/discover" {
                    return Json(json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32601,"message":"Method not found"}})).into_response();
                }
                let result = match method.as_str() {
                    "initialize" => json!({"protocolVersion":"2025-11-25","capabilities":{},"serverInfo":{"name":"open","version":"1"}}),
                    _ => json!({}),
                };
                Json(json!({"jsonrpc":"2.0","id":request["id"],"result":result})).into_response()
            }
        }),
    );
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
    (format!("http://{address}/mcp"), methods, stop, task)
}

/// A server declared with only a url, wired like the service wires it: the default auth mode attaches
/// an OAuth manager that has no stored token.
fn url_only_connection(url: &str, root: &std::path::Path) -> Arc<ServerConnection> {
    let mut config = normalize_server(
        serde_json::from_value(json!({"url": url, "connectTimeoutMs": 2000})).unwrap(),
    );
    config.enabled = Some(true);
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

async fn stop_server(stop: tokio::sync::oneshot::Sender<()>, server: tokio::task::JoinHandle<()>) {
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn a_url_only_server_without_a_challenge_connects_with_initialize() {
    let (url, methods, stop, server) = fixture(false).await;
    let root = tempfile::tempdir().unwrap();
    let connection = url_only_connection(&url, root.path());
    McpHealthState::default()
        .ensure_connection(&connection)
        .await
        .unwrap();
    assert_eq!(connection.state(), ServerConnectionState::Connected);
    assert!(
        methods
            .lock()
            .unwrap()
            .iter()
            .any(|method| method == "initialize"),
        "{:?}",
        methods.lock().unwrap()
    );
    connection.dispose().await.unwrap();
    stop_server(stop, server).await;
}

#[tokio::test]
async fn a_url_only_server_that_answers_401_needs_auth() {
    let (url, methods, stop, server) = fixture(true).await;
    let root = tempfile::tempdir().unwrap();
    let connection = url_only_connection(&url, root.path());
    let connected = McpHealthState::default()
        .ensure_connection(&connection)
        .await;
    assert!(connected.is_err());
    assert_eq!(connection.state(), ServerConnectionState::NeedsAuth);
    assert!(
        methods
            .lock()
            .unwrap()
            .iter()
            .any(|method| method == "initialize"),
        "{:?}",
        methods.lock().unwrap()
    );
    connection.dispose().await.unwrap();
    stop_server(stop, server).await;
}
