use crate::support;
use maho_ext_mcp::{
    config_schema::*,
    connection::*,
    errors::{McpError, McpErrorKind},
    health::with_mcp_session_expiry_retry,
    log::McpLogger,
};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};
fn config() -> McpServerConfig {
    McpServerConfig {
        enabled: Some(true),
        transport: Some(Transport::Stdio),
        command: Some(support::node()),
        args: Some(vec![support::senpi(
            "packages/coding-agent/test/mcp/fixtures/stdio-server.ts",
        )]),
        ..Default::default()
    }
}
#[tokio::test]
async fn diagnostic_overflow_kills_the_child_even_when_the_other_stream_stays_open() {
    for stream in ["stdout", "stderr"] {
        let root = tempfile::tempdir().unwrap();
        let mut config = config();
        config.args = Some(vec![
            "-e".into(),
            format!(
                "process.{stream}.write('x'.repeat(16384));process.stdin.resume();setInterval(()=>{{}},100000);"
            ),
        ]);
        let logger = Arc::new(Mutex::new(
            McpLogger::new("overflow", root.path(), None).unwrap(),
        ));
        let error = tokio::time::timeout(
            Duration::from_secs(3),
            maho_ext_mcp::diagnose::diagnose_mcp_connect_failure(
                "overflow",
                &config,
                None,
                &McpError::new(McpErrorKind::Connect, "failed"),
                logger,
            ),
        )
        .await
        .unwrap();
        assert!(error.message.contains(&"x".repeat(2048)));
        assert!(!error.message.contains("timed out"));
    }
}
/// Diagnoses a server that a wrapper starts and returns the message, once the server is gone. The
/// server connects to the test and then runs `connected`.
async fn diagnose_wrapped_server(connected: &str) -> String {
    use tokio::io::AsyncReadExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let root = tempfile::tempdir().unwrap();
    let mut config = config();
    // The script is a literal: Bun installed as `node` drops the arguments after `-e`.
    let server = serde_json::to_string(&format!(
        "require('node:net').connect({port},'127.0.0.1',()=>{{{connected}}});"
    ))
    .unwrap();
    config.args = Some(vec![
        "-e".into(),
        format!(
            "require('node:child_process').spawn(process.execPath,['-e',{server}],{{stdio:'inherit'}});"
        ),
    ]);
    let logger = Arc::new(Mutex::new(
        McpLogger::new("wrapped", root.path(), None).unwrap(),
    ));
    let error = maho_ext_mcp::diagnose::diagnose_mcp_connect_failure(
        "wrapped",
        &config,
        None,
        &McpError::new(McpErrorKind::Connect, "failed"),
        logger,
    )
    .await;
    let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
        .await
        .unwrap()
        .unwrap();
    // The server never writes to or closes its socket: that ends (EOF or reset) only with the server.
    let mut byte = [0; 1];
    let ended = tokio::time::timeout(Duration::from_secs(5), socket.read(&mut byte))
        .await
        .expect("the server outlived its diagnostic run");
    assert!(matches!(ended, Ok(0) | Err(_)));
    error.message
}
#[tokio::test]
async fn diagnostic_timeout_ends_the_server_behind_a_wrapper() {
    let message = diagnose_wrapped_server("").await;
    assert!(message.contains("timed out"), "{message}");
}
#[tokio::test]
async fn diagnostic_overflow_ends_the_server_behind_a_wrapper() {
    let message = diagnose_wrapped_server("process.stdout.write('x'.repeat(16384))").await;
    assert!(message.contains(&"x".repeat(2048)), "{message}");
    assert!(!message.contains("timed out"), "{message}");
}
#[tokio::test]
async fn stderr_diagnostics_are_redacted_and_retained() {
    let root = tempfile::tempdir().unwrap();
    let mut config = config();
    config.args.as_mut().unwrap().extend([
        "--fatal-missing-token".into(),
        "FOO_TOKEN=synthetic-secret".into(),
    ]);
    let connection = ServerConnection::new(
        "fatal",
        config,
        None,
        Arc::new(Mutex::new(
            McpLogger::new("fatal", root.path(), None).unwrap(),
        )),
    );
    let error = connection
        .connect()
        .await
        .err()
        .expect("fatal fixture fails");
    assert!(
        error
            .message
            .contains("FATAL: missing FOO_TOKEN=<redacted:")
    );
    assert!(!error.message.contains("synthetic-secret"));
    assert_eq!(
        connection.last_error().expect("last error").message,
        error.message
    );
    connection.dispose().await.unwrap();
}
#[tokio::test]
async fn missing_command_diagnostic_reports_spawn_environment() {
    let root = tempfile::tempdir().unwrap();
    let mut config = config();
    config.command = Some("definitely-not-a-real-mcp-command".into());
    config.cwd = Some(root.path().display().to_string());
    let connection = ServerConnection::new(
        "missing",
        config,
        Some(BTreeMap::from([(
            "PATH".into(),
            "/tmp/mcp-fixture-bin".into(),
        )])),
        Arc::new(Mutex::new(
            McpLogger::new("missing", root.path(), None).unwrap(),
        )),
    );
    let error = connection
        .connect()
        .await
        .err()
        .expect("missing command fails");
    assert!(
        error
            .message
            .contains("command not found: definitely-not-a-real-mcp-command")
    );
    assert!(error.message.contains("PATH: /tmp/mcp-fixture-bin"));
    assert!(error.message.contains(root.path().to_str().unwrap()));
    connection.dispose().await.unwrap();
}
#[tokio::test]
async fn second_session_expiry_suspends_after_exactly_one_renewal() {
    let root = tempfile::tempdir().unwrap();
    let connection = ServerConnection::new(
        "expiry",
        config(),
        None,
        Arc::new(Mutex::new(
            McpLogger::new("expiry", root.path(), None).unwrap(),
        )),
    );
    connection.connect().await.unwrap();
    let mut attempts = 0;
    let result = with_mcp_session_expiry_retry(&connection, || {
        attempts += 1;
        async {
            Err::<(), _>(McpError::new(
                McpErrorKind::SessionExpired,
                "MCP error -32001: session expired",
            ))
        }
    })
    .await;
    assert_eq!(attempts, 2);
    assert_eq!(result.unwrap_err().kind, McpErrorKind::SessionExpired);
    assert_eq!(connection.state(), ServerConnectionState::Suspended);
    assert_eq!(connection.generation(), 1);
    tokio::time::timeout(Duration::from_secs(5), connection.dispose())
        .await
        .unwrap()
        .unwrap();
}
