use super::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

const WAIT: Duration = Duration::from_secs(10);

fn make_broker(
    offer: Option<&str>,
    timeout: Duration,
) -> (ToolkitBroker, mpsc::UnboundedReceiver<Value>) {
    let (sender, requests) = mpsc::unbounded_channel();
    let publish: Publish = Arc::new(move |data: &Value| {
        let _ = sender.send(data.clone());
    });
    (
        ToolkitBroker::new(parse_offer(offer), publish, timeout),
        requests,
    )
}

async fn next_request(requests: &mut mpsc::UnboundedReceiver<Value>) -> Value {
    tokio::time::timeout(WAIT, requests.recv())
        .await
        .ok()
        .flatten()
        .expect("toolkit request event")
}

fn acquire_params(toolkit: &str) -> Value {
    json!({"op": "acquire", "toolkit": toolkit})
}

fn token_file(dir: &tempfile::TempDir) -> PathBuf {
    let path = dir.path().join("token");
    std::fs::write(&path, "secret-token\n").expect("token file");
    path
}

#[test]
fn offers_are_trimmed_and_deduplicated() {
    assert_eq!(
        parse_offer(Some(" thread ,,browser , thread")),
        ["thread", "browser"]
    );
    assert!(parse_offer(None).is_empty());
    assert!(parse_offer(Some("  ,")).is_empty());
}

#[tokio::test]
async fn nothing_offered_answers_without_asking_the_app() {
    // Given a session context without omo_toolkits
    let (broker, mut requests) = make_broker(None, ACQUIRE_TIMEOUT);
    // When a cell acquires a toolkit, or sends a malformed request
    let unavailable = broker
        .acquire(&acquire_params("browser"), std::future::pending())
        .await;
    let invalid = broker
        .acquire(&json!({"op": "x"}), std::future::pending())
        .await;
    // Then the replies say so and no request reaches the app
    assert_eq!(unavailable, json!({"ok": false, "reason": "unavailable"}));
    assert_eq!(invalid, json!({"ok": false, "reason": "invalid_request"}));
    assert!(requests.try_recv().is_err());
}

#[tokio::test]
async fn an_offered_toolkit_is_granted_once() {
    // Given the app offers thread and browser
    let (broker, mut requests) = make_broker(Some(" thread ,,browser , thread"), ACQUIRE_TIMEOUT);
    assert_eq!(
        broker
            .acquire(&acquire_params("canvas"), std::future::pending())
            .await,
        json!({"ok": false, "reason": "unavailable"})
    );
    let dir = tempfile::tempdir().expect("tempdir");
    let token = token_file(&dir);
    // When a cell acquires browser
    let waiting = {
        let broker = broker.clone();
        tokio::spawn(async move {
            broker
                .acquire(&acquire_params("browser"), std::future::pending())
                .await
        })
    };
    // Then one request event names the toolkit
    let request = next_request(&mut requests).await;
    assert_eq!(request["toolkit"], json!("browser"));
    let id = request["requestId"].clone();
    // When the app grants it
    let grant = json!({"endpoint": "http://127.0.0.1:4100/mcp", "tokenFile": token});
    assert_eq!(
        broker.grant(&json!({"requestId": id, "grant": grant})),
        json!({"accepted": true})
    );
    // Then the cell receives the grant, and a second answer is not accepted
    let reply = tokio::time::timeout(WAIT, waiting)
        .await
        .expect("acquire settles")
        .expect("acquire task");
    assert_eq!(reply, json!({"ok": true, "grant": grant}));
    assert_eq!(
        broker.grant(&json!({"requestId": id, "grant": grant})),
        json!({"accepted": false})
    );
    assert!(requests.try_recv().is_err());
}

#[tokio::test]
async fn unsafe_grants_are_refused() {
    let dir = tempfile::tempdir().expect("tempdir");
    let token = token_file(&dir);
    let token = token.to_str().expect("utf-8 path");
    let rejected = [
        json!({"endpoint": "https://127.0.0.1:1", "tokenFile": token}),
        json!({"endpoint": "http://localhost:1", "tokenFile": token}),
        json!({"endpoint": "http://u:p@127.0.0.1:1", "tokenFile": token}),
        json!({"endpoint": "http://127.0.0.1:1/?t=x", "tokenFile": token}),
        json!({"endpoint": "http://127.0.0.1:1", "tokenFile": "relative/token"}),
    ];
    for grant in rejected {
        // Given a pending browser request
        let (broker, mut requests) = make_broker(Some("browser"), ACQUIRE_TIMEOUT);
        let waiting = {
            let broker = broker.clone();
            tokio::spawn(async move {
                broker
                    .acquire(&acquire_params("browser"), std::future::pending())
                    .await
            })
        };
        let request = next_request(&mut requests).await;
        // When the app answers with an unsafe grant
        let answer = broker.grant(&json!({"requestId": request["requestId"], "grant": grant}));
        // Then the request settles as an invalid grant
        assert_eq!(answer, json!({"accepted": true}));
        let reply = tokio::time::timeout(WAIT, waiting)
            .await
            .expect("acquire settles")
            .expect("acquire task");
        assert_eq!(
            reply,
            json!({"ok": false, "reason": "invalid_grant"}),
            "{grant}"
        );
    }
}

#[tokio::test]
async fn an_unanswered_request_times_out_or_is_cancelled() {
    // Given a short injected timeout and no answer from the app
    let (broker, mut requests) = make_broker(Some("browser"), Duration::from_millis(50));
    // When the call waits
    let reply = broker
        .acquire(&acquire_params("browser"), std::future::pending())
        .await;
    // Then it times out
    assert_eq!(reply, json!({"ok": false, "reason": "timeout"}));
    next_request(&mut requests).await;

    // Given the default timeout and an abortable call
    let (broker, mut requests) = make_broker(Some("browser"), ACQUIRE_TIMEOUT);
    let (abort, aborted) = oneshot::channel::<()>();
    let waiting = {
        let broker = broker.clone();
        tokio::spawn(async move {
            broker
                .acquire(&acquire_params("browser"), async {
                    let _ = aborted.await;
                })
                .await
        })
    };
    next_request(&mut requests).await;
    // When the call is aborted
    let _ = abort.send(());
    // Then it reports cancelled
    let reply = tokio::time::timeout(WAIT, waiting)
        .await
        .expect("acquire settles")
        .expect("acquire task");
    assert_eq!(reply, json!({"ok": false, "reason": "cancelled"}));
}

/// A loopback MCP server listing `send` and the invalid `x y`; reports (method, authorization).
fn fake_mcp_server() -> (String, std::sync::mpsc::Receiver<(String, String)>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let endpoint = format!("http://{}/mcp", listener.local_addr().expect("address"));
    let (sender, seen) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { break };
            let sender = sender.clone();
            std::thread::spawn(move || answer(stream, &sender));
        }
    });
    (endpoint, seen)
}

fn answer(mut stream: TcpStream, seen: &std::sync::mpsc::Sender<(String, String)>) {
    let Ok(clone) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(clone);
    let mut length = 0;
    let mut authorization = String::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            match name.trim().to_ascii_lowercase().as_str() {
                "content-length" => length = value.trim().parse().unwrap_or(0),
                "authorization" => value.trim().clone_into(&mut authorization),
                _ => {}
            }
        }
    }
    let mut body = vec![0; length];
    if reader.read_exact(&mut body).is_err() {
        return;
    }
    let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let method = request["method"].as_str().unwrap_or_default().to_owned();
    let _ = seen.send((method.clone(), authorization));
    if method == "tools/call" && request["params"]["name"] == json!("hang") {
        // Never answer; hold the connection until the client drops it.
        let _ = reader.read_to_end(&mut Vec::new());
        return;
    }
    let result = match method.as_str() {
        "initialize" => Some(json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "fake-app", "version": "1"}
        })),
        "tools/list" => Some(json!({"tools": [
            {"name": "send", "description": "Send a message", "inputSchema": {"type": "object"}},
            {"name": "hang", "description": "Never answers", "inputSchema": {"type": "object"}},
            {"name": "x y", "inputSchema": {"type": "object"}}
        ]})),
        "tools/call" => Some(json!({"content": [{"type": "text", "text": "sent"}]})),
        _ => None,
    };
    let response = match result {
        Some(result) => {
            let body = json!({"jsonrpc": "2.0", "id": request["id"], "result": result}).to_string();
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: s1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        }
        None => {
            "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
        }
    };
    let _ = stream.write_all(response.as_bytes());
}

type Registered = Arc<Mutex<Vec<ToolDefinition>>>;

fn thread_toolkit(broker: ToolkitBroker) -> (Arc<ThreadToolkit>, Registered) {
    thread_toolkit_with(broker, DiscoveryLimits::default())
}

fn thread_toolkit_with(
    broker: ToolkitBroker,
    limits: DiscoveryLimits,
) -> (Arc<ThreadToolkit>, Registered) {
    let registered: Registered = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&registered);
    let thread = ThreadToolkit::new(
        broker,
        Arc::new(move |definition: ToolDefinition| -> Result<(), String> {
            lock(&sink).push(definition);
            Ok(())
        }),
        Arc::new(|name: &str| name == "desktop_taken"),
        limits,
    );
    (thread, registered)
}

/// A loopback endpoint that accepts connections and never answers.
fn silent_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let endpoint = format!("http://{}/mcp", listener.local_addr().expect("address"));
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming() {
            let Ok(stream) = stream else { break };
            held.push(stream);
        }
    });
    endpoint
}

/// Grants the next thread toolkit request with `endpoint`.
async fn grant_thread(
    broker: &ToolkitBroker,
    requests: &mut mpsc::UnboundedReceiver<Value>,
    endpoint: &str,
    token: &Path,
) {
    let request = next_request(requests).await;
    assert_eq!(request["toolkit"], json!("thread"));
    let answer = broker.grant(&json!({
        "requestId": request["requestId"],
        "grant": {"endpoint": endpoint, "tokenFile": token}
    }));
    assert_eq!(answer, json!({"accepted": true}));
}

#[tokio::test]
async fn the_first_turn_does_not_wait_forever_for_a_silent_toolkit() {
    // Given the app grants a thread toolkit whose endpoint never answers, and a short first-turn
    // wait
    let dir = tempfile::tempdir().expect("tempdir");
    let token = token_file(&dir);
    let (broker, mut requests) = make_broker(Some("thread"), ACQUIRE_TIMEOUT);
    let (thread, registered) = thread_toolkit_with(
        broker.clone(),
        DiscoveryLimits {
            first_turn: Duration::from_millis(100),
            ..DiscoveryLimits::default()
        },
    );
    thread.start();
    grant_thread(&broker, &mut requests, &silent_server(), &token).await;
    // When the first turn starts
    // Then it stops waiting after the first-turn limit, with nothing registered
    tokio::time::timeout(WAIT, thread.before_turn())
        .await
        .expect("the first turn starts without the toolkit");
    assert!(lock(&registered).is_empty());
    thread.shutdown();
}

#[tokio::test]
async fn a_silent_toolkit_fails_discovery_and_is_retried() {
    // Given the app grants a thread toolkit whose endpoint never answers, and a short discovery
    // limit
    let dir = tempfile::tempdir().expect("tempdir");
    let token = token_file(&dir);
    let (broker, mut requests) = make_broker(Some("thread"), ACQUIRE_TIMEOUT);
    let (thread, registered) = thread_toolkit_with(
        broker.clone(),
        DiscoveryLimits {
            discovery: Duration::from_millis(100),
            ..DiscoveryLimits::default()
        },
    );
    thread.start();
    grant_thread(&broker, &mut requests, &silent_server(), &token).await;
    // When the first turn waits for that attempt
    tokio::time::timeout(WAIT, thread.before_turn())
        .await
        .expect("discovery gives up");
    // Then nothing is registered and the toolkit is asked for again two turns later
    assert!(lock(&registered).is_empty());
    thread.before_turn().await;
    assert!(requests.try_recv().is_err());
    thread.before_turn().await;
    let retry = next_request(&mut requests).await;
    assert_eq!(retry["toolkit"], json!("thread"));
    thread.shutdown();
}

#[tokio::test]
async fn the_thread_toolkit_registers_its_tools() {
    // Given thread is offered and the app serves an MCP endpoint
    let (endpoint, seen) = fake_mcp_server();
    let dir = tempfile::tempdir().expect("tempdir");
    let token = token_file(&dir);
    let (broker, mut requests) = make_broker(Some("thread"), ACQUIRE_TIMEOUT);
    let (thread, registered) = thread_toolkit(broker.clone());
    // When the session starts and the app grants the thread toolkit
    thread.start();
    let request = next_request(&mut requests).await;
    assert_eq!(request["toolkit"], json!("thread"));
    broker.grant(&json!({
        "requestId": request["requestId"],
        "grant": {"endpoint": endpoint, "tokenFile": token}
    }));
    tokio::time::timeout(WAIT, thread.before_turn())
        .await
        .expect("first turn waits for discovery");
    // Then desktop_send and desktop_hang are registered and the invalid descriptor is skipped
    let tools = lock(&registered).clone();
    let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
    assert_eq!(names, ["desktop_send", "desktop_hang"]);
    // When the agent calls it
    let signal = maho_ext_api::AbortSignal::default();
    let result = (tools[0].execute)(ToolCall {
        id: "call",
        params: json!({"text": "hi"}),
        signal,
        on_update: None,
        context: None,
    })
    .await
    .expect("tool call");
    // Then the app receives the call with the token from the file
    assert!(
        matches!(result.content.first(), Some(ToolContent::Text { text, .. }) if text == "sent")
    );
    let calls: Vec<(String, String)> = seen.try_iter().collect();
    assert!(
        calls.contains(&("tools/call".to_owned(), "Bearer secret-token".to_owned())),
        "{calls:?}"
    );

    // When the agent calls a tool the app never answers, and the call is aborted
    let signal = maho_ext_api::AbortSignal::default();
    let pending = (tools[1].execute)(ToolCall {
        id: "hang",
        params: json!({}),
        signal: signal.clone(),
        on_update: None,
        context: None,
    });
    let aborter = tokio::task::spawn_blocking(move || {
        // Abort once the app has received the call.
        let received = seen
            .recv_timeout(WAIT)
            .is_ok_and(|(method, _)| method == "tools/call");
        signal.abort();
        received
    });
    // Then the call ends as aborted
    let outcome = tokio::time::timeout(WAIT, pending)
        .await
        .expect("the aborted call ends");
    assert!(matches!(outcome, Err(ToolError::Aborted)), "{outcome:?}");
    assert!(aborter.await.expect("aborter"), "the app received the call");
    thread.shutdown();
}

#[tokio::test]
async fn a_refused_thread_toolkit_is_retried_two_turns_later_without_waiting() {
    // Given the app refuses the session-start request
    let (broker, mut requests) = make_broker(Some("thread"), ACQUIRE_TIMEOUT);
    let (thread, registered) = thread_toolkit(broker.clone());
    thread.start();
    let first = next_request(&mut requests).await;
    broker.grant(&json!({"requestId": first["requestId"], "refusal": {"reason": "busy"}}));
    // When the first turn starts, it waits for that attempt
    tokio::time::timeout(WAIT, thread.before_turn())
        .await
        .expect("first turn");
    // Then the next turn neither waits nor asks again
    tokio::time::timeout(WAIT, thread.before_turn())
        .await
        .expect("second turn");
    assert!(requests.try_recv().is_err());
    // And the turn after that retries in the background
    thread.before_turn().await;
    let retry = next_request(&mut requests).await;
    assert_eq!(retry["toolkit"], json!("thread"));
    assert!(lock(&registered).is_empty());
    thread.shutdown();
}

#[test]
fn retry_gaps_grow_and_then_repeat() {
    let mut schedule = RetrySchedule::default();
    let mut due_after = Vec::new();
    for _ in 0..4 {
        schedule.on_failure();
        let mut turns = 1;
        while !schedule.on_turn() {
            turns += 1;
        }
        due_after.push(turns);
    }
    assert_eq!(due_after, [2, 3, 5, 5]);
}

#[test]
fn call_results_keep_errors_and_structured_content() {
    let result = map_call_result(&json!({
        "content": [{"type": "image", "data": "AAAA", "mimeType": "image/jpeg"}],
        "isError": true,
        "structuredContent": {"n": 1}
    }));
    assert_eq!(result.is_error, Some(true));
    assert_eq!(result.structured_content, Some(json!({"n": 1})));
    assert!(
        matches!(result.content.first(), Some(ToolContent::Image { mime_type, .. }) if mime_type == "image/jpeg")
    );
}
