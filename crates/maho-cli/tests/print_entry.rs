const SAFETY_BOUND: std::time::Duration = std::time::Duration::from_secs(60);

#[tokio::test]
async fn real_print_entry_streams_loopback_model_and_exits() {
    run_print_entry(false, None, "expanded acceptance fixture").await;
}

#[tokio::test]
async fn real_print_entry_suppresses_project_context_when_requested() {
    run_print_entry(true, None, "expanded acceptance fixture").await;
}

/// senpi main.ts `readPipedStdin`: piped stdin is trimmed before it prefixes the first message.
#[tokio::test]
async fn real_print_entry_trims_piped_stdin() {
    run_print_entry(
        false,
        Some(b"piped context\n"),
        "piped context/acceptance fixture",
    )
    .await;
}

#[tokio::test]
async fn real_print_entry_decodes_cp949_stdin_and_warns_about_an_unknown_encoding() {
    const WARNING: &str = "Warning: stdin is not UTF-8, UTF-16 or CP949 text";
    let stderr = run_print_entry(
        false,
        Some(b"\xc7\xd1\xb1\xdb\r\n"),
        "한글/acceptance fixture",
    )
    .await;
    assert!(!stderr.contains(WARNING), "{stderr}");
    let stderr = run_print_entry(false, Some(b"caf\xe9\n"), "caf\u{fffd}/acceptance fixture").await;
    assert!(stderr.contains(WARNING), "{stderr}");
}

/// senpi `applyExtensionFlagValues` + `resolveModelScope`: an unregistered `--flag` is a runtime
/// error (exit 1) and an unmatched `--models` pattern is a `Warning:` line.
#[tokio::test]
async fn real_print_entry_rejects_unknown_extension_flags_and_warns_on_unmatched_scope() {
    let dir = tempfile::tempdir().expect("print-entry fixture operation");
    std::fs::create_dir_all(dir.path().join(".omo")).expect("print-entry fixture operation");
    std::fs::write(dir.path().join(".omo/onboarding-completed"), "{}\n")
        .expect("print-entry fixture operation");
    let agent = dir.path().join("agent");
    std::fs::create_dir(&agent).expect("print-entry fixture operation");
    std::fs::write(agent.join("models.json"), serde_json::json!({"providers":{"offline":{
        "api":"openai-completions", "baseUrl":"http://127.0.0.1:9/v1", "apiKey":"offline-fixture",
        "models":[{"id":"offline","reasoning":false,"input":["text"],"contextWindow":128000,"maxTokens":4096}]
    }}}).to_string()).expect("print-entry fixture operation");
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_mhc"));
    command
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .env("MAHO_CODING_AGENT_DIR", &agent)
        .env_remove("__PI_INTERNAL_SPAWN")
        .args([
            "-p",
            "--offline",
            "--no-session",
            "--no-tools",
            "--no-extensions",
            "--model",
            "offline/offline",
            "--models",
            "nomatch-fixture*",
            "--definitely-unknown-flag=1",
            "hello",
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if cfg!(windows) {
        command.env("USERPROFILE", dir.path());
    }
    let child = command.spawn().expect("print-entry fixture operation");
    let output = tokio::time::timeout(SAFETY_BOUND, child.wait_with_output())
        .await
        .expect("print entry finished within the safety bound")
        .expect("print-entry fixture operation");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("Error: Unknown option: --definitely-unknown-flag"),
        "{stderr}"
    );
    assert!(
        stderr.contains("Warning: No models match pattern \"nomatch-fixture*\""),
        "{stderr}"
    );
}

/// A persisted print run holds its session file before the first write, and the holder's boot and
/// process-start identity is read in process: with no shell on `PATH` the session is still written.
/// The `powershell` probe it replaces took 47-70 s on a loaded Windows runner before the first request.
#[tokio::test]
async fn real_print_entry_persists_its_session_with_no_shell_on_path() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("print-entry fixture operation");
    let address = listener
        .local_addr()
        .expect("print-entry fixture operation");
    let dir = tempfile::tempdir().expect("print-entry fixture operation");
    std::fs::create_dir_all(dir.path().join(".omo")).expect("print-entry fixture operation");
    std::fs::write(dir.path().join(".omo/onboarding-completed"), "{}\n")
        .expect("print-entry fixture operation");
    let agent = dir.path().join("agent");
    std::fs::create_dir_all(agent.join("omo-senpi/omo-native"))
        .expect("print-entry fixture operation");
    std::fs::write(
        agent.join("omo-senpi/omo-native/onboarding-completed"),
        "{}\n",
    )
    .expect("print-entry fixture operation");
    std::fs::write(agent.join("models.json"), serde_json::json!({"providers":{"offline":{
        "api":"openai-completions", "baseUrl":format!("http://{address}/v1"), "apiKey":"offline-fixture",
        "models":[{"id":"offline","reasoning":false,"input":["text"],"contextWindow":128000,"maxTokens":4096}]
    }}}).to_string()).expect("print-entry fixture operation");
    let sessions = dir.path().join("sessions");
    let empty_path = dir.path().join("empty-path");
    std::fs::create_dir(&empty_path).expect("print-entry fixture operation");
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_mhc"));
    command
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .env("MAHO_CODING_AGENT_DIR", &agent)
        .env("PATH", &empty_path)
        .env_remove("__PI_INTERNAL_SPAWN")
        .args([
            "-p",
            "--offline",
            "--no-tools",
            "--no-extensions",
            "--no-skills",
            "--no-prompt-templates",
            "--session-dir",
        ])
        .arg(&sessions)
        .args(["--model", "offline/offline", "hello"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if cfg!(windows) {
        command.env("USERPROFILE", dir.path());
    }
    let child = command.spawn().expect("print-entry fixture operation");
    let output = tokio::time::timeout(SAFETY_BOUND, async {
        serve_one_completion(&listener).await?;
        child.wait_with_output().await
    })
    .await
    .expect("print entry finished within the safety bound")
    .expect("print-entry fixture operation");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "offline acceptance\n",
        "{stderr}"
    );
    assert!(
        !stderr.contains("Failed to persist session entry"),
        "{stderr}"
    );
    let entries: Vec<serde_json::Value> = std::fs::read_dir(&sessions)
        .expect("the session directory exists")
        .flatten()
        .filter(|entry| {
            entry
                .path()
                .extension()
                .and_then(|extension| extension.to_str())
                == Some("jsonl")
        })
        .flat_map(|entry| {
            std::fs::read_to_string(entry.path())
                .expect("print-entry fixture operation")
                .lines()
                .map(|line| {
                    serde_json::from_str::<serde_json::Value>(line).expect("session entry is JSON")
                })
                .collect::<Vec<_>>()
        })
        .collect();
    assert!(
        entries.iter().any(|entry| entry["type"] == "session"),
        "the session header is persisted: {entries:?}; {stderr}"
    );
    assert!(
        entries.iter().any(|entry| entry["type"] == "message"
            && entry["message"]["role"] == "assistant"
            && entry["message"].to_string().contains("offline acceptance")),
        "the assistant reply is persisted: {entries:?}; {stderr}"
    );
}

/// A proxy that does not open the connection is named, without its password: the URL of the model says
/// nothing about what to fix.
#[tokio::test]
async fn a_failing_proxy_is_named_in_the_error_of_every_api() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let bind = || tokio::net::TcpListener::bind("127.0.0.1:0");
    let refusing = bind().await.expect("proxy");
    let absent = bind().await.expect("free port");
    let address = |listener: &tokio::net::TcpListener| {
        listener.local_addr().expect("proxy address").to_string()
    };
    let proxies = [
        (
            address(&refusing),
            "the proxy did not open the connection to the server",
        ),
        (
            address(&absent),
            "nothing accepts connections at this address",
        ),
    ];
    drop(absent);
    tokio::spawn(async move {
        loop {
            let (mut client, _) = refusing.accept().await.expect("accept");
            tokio::spawn(async move {
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    // An mhc that ends may leave a connection without a whole request.
                    let Ok(byte) = client.read_u8().await else {
                        return;
                    };
                    head.push(byte);
                }
                let _ = client.write_all(b"HTTP/1.1 403 Forbidden\r\n\r\n").await;
            });
        }
    });
    let dir = tempfile::tempdir().expect("home");
    std::fs::create_dir_all(dir.path().join(".omo")).expect("home");
    std::fs::write(dir.path().join(".omo/onboarding-completed"), "{}\n").expect("home");
    let agent = dir.path().join("agent");
    std::fs::create_dir(&agent).expect("agent dir");
    std::fs::write(
        agent.join("settings.json"),
        r#"{"retry":{"enabled":false,"provider":{"maxRetries":0}}}"#,
    )
    .expect("settings");
    let apis = [
        "openai-completions",
        "openai-responses",
        "anthropic-messages",
        "google-generative-ai",
        "mistral-conversations",
    ];
    let providers: serde_json::Map<String, serde_json::Value> = apis
        .iter()
        .map(|api| {
            let provider = serde_json::json!({
                "api": api, "baseUrl": "https://model.invalid/v1", "apiKey": "fixture",
                "models": [{"id": "m", "reasoning": false, "input": ["text"],
                    "contextWindow": 128000, "maxTokens": 4096}],
            });
            (format!("behind-{api}"), provider)
        })
        .collect();
    std::fs::write(
        agent.join("models.json"),
        serde_json::json!({ "providers": providers }).to_string(),
    )
    .expect("models");
    for (proxy, reason) in &proxies {
        for api in apis {
            let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_mhc"));
            command
                .current_dir(dir.path())
                .env("HOME", dir.path())
                .env("MAHO_CODING_AGENT_DIR", &agent)
                .env_remove("__PI_INTERNAL_SPAWN")
                .env("HTTPS_PROXY", format!("http://user:secret@{proxy}"))
                .args(["-p", "--offline", "--no-session", "--no-tools"])
                .args(["--no-extensions", "--model"])
                .args([&format!("behind-{api}/m"), "hello"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true);
            for name in ["https_proxy", "NO_PROXY", "no_proxy"] {
                // Windows has one variable for both spellings.
                if !cfg!(windows) || name != "https_proxy" {
                    command.env_remove(name);
                }
            }
            if cfg!(windows) {
                command.env("USERPROFILE", dir.path());
            }
            let output = tokio::time::timeout(SAFETY_BOUND, command.output())
                .await
                .expect("the run ends")
                .expect("mhc runs");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(1), "{api}: {stderr}");
            assert!(
                stderr.contains(&format!("through the proxy http://{proxy}: {reason}")),
                "{api}: {stderr}"
            );
            assert!(!stderr.contains("secret"), "{api}: {stderr}");
        }
    }
}

/// Where a command that the bash tool started in the test below reports to.
const COMMAND_ADDRESS: &str = "MHC_PRINT_TEST_ADDRESS";

/// Ctrl+C, or Ctrl+Break on Windows, ends a print run with the interrupt code, and the command that
/// its bash tool started ends as well. This test is also that command.
#[tokio::test]
async fn an_interrupted_print_run_ends_its_command_and_reports_the_interrupt() {
    use tokio::io::AsyncReadExt;
    if let Ok(address) = std::env::var(COMMAND_ADDRESS) {
        // Blocks until this process is ended.
        let mut started = std::net::TcpStream::connect(address).expect("report the start");
        let _ = std::io::Read::read_to_end(&mut started, &mut Vec::new());
        return;
    }
    let bind = || tokio::net::TcpListener::bind("127.0.0.1:0");
    let model = bind().await.expect("model listener");
    let started = bind().await.expect("command listener");
    let model_address = model.local_addr().expect("model address");
    let command_address = started.local_addr().expect("command address");
    let dir = tempfile::tempdir().expect("home");
    std::fs::create_dir_all(dir.path().join(".omo")).expect("state folder");
    std::fs::write(dir.path().join(".omo/onboarding-completed"), "{}\n").expect("onboarding");
    let agent = dir.path().join("agent");
    std::fs::create_dir_all(agent.join("omo-senpi/omo-native")).expect("agent folder");
    std::fs::write(
        agent.join("omo-senpi/omo-native/onboarding-completed"),
        "{}\n",
    )
    .expect("onboarding");
    std::fs::write(agent.join("models.json"), serde_json::json!({"providers":{"offline":{
        "api":"openai-completions", "baseUrl":format!("http://{model_address}/v1"), "apiKey":"offline-fixture",
        "models":[{"id":"offline","reasoning":false,"input":["text"],"contextWindow":128000,"maxTokens":4096}]
    }}}).to_string()).expect("models");
    // Git Bash takes a Windows path with slashes.
    let this_test = std::env::current_exe()
        .expect("test executable")
        .to_string_lossy()
        .replace('\\', "/");
    let shell_command = format!(
        "{COMMAND_ADDRESS}={command_address} '{this_test}' --exact --nocapture \
         print_entry::an_interrupted_print_run_ends_its_command_and_reports_the_interrupt"
    );
    let arguments = serde_json::json!({ "command": shell_command }).to_string();
    let chunk = |delta: serde_json::Value, finish_reason: Option<&str>| {
        serde_json::json!({
            "id": "offline", "object": "chat.completion.chunk", "created": 0, "model": "offline",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}],
        })
    };
    let call = chunk(
        serde_json::json!({"role": "assistant", "tool_calls": [{
            "index": 0, "id": "call_1", "type": "function",
            "function": {"name": "bash", "arguments": arguments},
        }]}),
        None,
    );
    let end = chunk(serde_json::json!({}), Some("tool_calls"));
    let body = format!("data: {call}\n\ndata: {end}\n\ndata: [DONE]\n\n");

    #[cfg(windows)]
    interrupts::ensure_console();
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_mhc"));
    command
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .env("USERPROFILE", dir.path())
        .env("MAHO_CODING_AGENT_DIR", &agent)
        .env_remove("__PI_INTERNAL_SPAWN")
        .args([
            "-p",
            "--offline",
            "--no-session",
            "--no-extensions",
            "--no-skills",
            "--no-prompt-templates",
            "--tools",
            "bash",
            "--model",
            "offline/offline",
            "hello",
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(interrupts::CREATE_NEW_PROCESS_GROUP);
    let mut mhc = command.spawn().expect("start mhc");
    tokio::time::timeout(SAFETY_BOUND, async {
        let (mut request, _) = model.accept().await.expect("model request");
        answer_request(&mut request, &body)
            .await
            .expect("model answer");
        // Whatever the quit still asks the model is refused at once.
        drop(model);
        let (mut running, _) = started.accept().await.expect("command started");

        interrupts::interrupt(mhc.id().expect("mhc is running"));
        let status = mhc.wait().await.expect("mhc ended");
        assert_eq!(status.code(), Some(130));
        // A killed process ends its connection: in order on Unix, with a reset on Windows.
        assert!(matches!(running.read(&mut [0]).await, Ok(0) | Err(_)));
    })
    .await
    .expect("the run ended within the safety bound");
}

#[cfg(unix)]
mod interrupts {
    /// Only `mhc` gets the signal, not the command it started.
    pub fn interrupt(mhc: u32) {
        use nix::{
            sys::signal::{Signal, kill},
            unistd::Pid,
        };
        let mhc = i32::try_from(mhc).expect("process id");
        kill(Pid::from_raw(mhc), Signal::SIGINT).expect("interrupt mhc");
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod interrupts {
    use windows_sys::Win32::System::Console::{
        AllocConsole, CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent,
    };

    /// A console event reaches a chosen process only as the leader of its own group. Windows ignores
    /// Ctrl+C in such a group, so the test uses Ctrl+Break.
    pub const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

    /// Console events reach only processes on the same console, and a service has none.
    pub fn ensure_console() {
        // SAFETY: no preconditions. It fails when there is a console already, which is fine.
        let _ = unsafe { AllocConsole() };
    }

    pub fn interrupt(mhc: u32) {
        // SAFETY: no preconditions; an unknown group makes the call fail.
        let sent = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, mhc) };
        assert_ne!(sent, 0, "{}", std::io::Error::last_os_error());
    }
}

/// Answers ONE chat-completions request with a fixed streamed reply.
async fn serve_one_completion(listener: &tokio::net::TcpListener) -> std::io::Result<()> {
    let (mut connection, _) = listener.accept().await?;
    answer_completion(&mut connection).await
}

pub async fn answer_completion(
    connection: &mut (impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin),
) -> std::io::Result<()> {
    let body = concat!(
        "data: {\"id\":\"offline\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"offline\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"offline acceptance\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"offline\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"offline\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    answer_request(connection, body).await
}

/// Reads one request and answers it with the event stream `body`.
async fn answer_request(
    connection: &mut (impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin),
    body: &str,
) -> std::io::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut request = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        let count = connection.read(&mut chunk).await?;
        if count == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "request closed before body",
            ));
        }
        request.extend_from_slice(&chunk[..count]);
        if let Some(end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&request[..end]);
            let length = headers
                .lines()
                .find_map(|line| {
                    line.split_once(':')
                        .filter(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                        .map(|(_, value)| value.trim())
                })
                .ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, "missing content length")
                })?
                .parse::<usize>()
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
            if request.len() >= end + 4 + length {
                break;
            }
        }
    }
    connection.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await?;
    connection.flush().await
}

/// Runs one print turn whose first user text must be `expected_text`; returns its stderr.
async fn run_print_entry(
    no_context_files: bool,
    piped_stdin: Option<&[u8]>,
    expected_text: &str,
) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("print-entry fixture operation");
    let address = listener
        .local_addr()
        .expect("print-entry fixture operation");
    let dir = tempfile::tempdir().expect("print-entry fixture operation");
    std::fs::create_dir_all(dir.path().join(".omo")).expect("print-entry fixture operation");
    std::fs::write(dir.path().join(".omo/onboarding-completed"), "{}\n")
        .expect("print-entry fixture operation");
    let agent = dir.path().join("agent");
    std::fs::create_dir(&agent).expect("print-entry fixture operation");
    // Onboarding state lives under the agent home (`getOmoNativeStateDir` -> `<agentDir>/omo-senpi/omo-native`);
    // headless startup claims and injects it like upstream onboarding/component.ts, so mark it complete there.
    std::fs::create_dir_all(agent.join("omo-senpi/omo-native"))
        .expect("print-entry fixture operation");
    std::fs::write(
        agent.join("omo-senpi/omo-native/onboarding-completed"),
        "{}\n",
    )
    .expect("print-entry fixture operation");
    std::fs::create_dir(agent.join("prompts")).expect("print-entry fixture operation");
    std::fs::write(
        agent.join("prompts/default.md"),
        "default prompt must not load",
    )
    .expect("print-entry fixture operation");
    std::fs::write(dir.path().join("acceptance.md"), "expanded acceptance $1")
        .expect("print-entry fixture operation");
    std::fs::write(dir.path().join("system.md"), "fixture custom system")
        .expect("print-entry fixture operation");
    std::fs::write(dir.path().join("append.md"), "fixture file append")
        .expect("print-entry fixture operation");
    std::fs::write(dir.path().join("AGENTS.md"), "CONTEXT_FIXTURE_7f29")
        .expect("print-entry fixture operation");
    std::fs::write(agent.join("models.json"), serde_json::json!({"providers":{"offline":{
        "api":"openai-completions", "baseUrl":format!("http://{address}/v1"), "apiKey":"offline-fixture",
        "models":[{"id":"offline","reasoning":false,"input":["text"],"contextWindow":128000,"maxTokens":4096}]
    }}}).to_string()).expect("print-entry fixture operation");
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_mhc"));
    command
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .env("MAHO_CODING_AGENT_DIR", &agent)
        .env_remove("__PI_INTERNAL_SPAWN")
        .args([
            "-p",
            "--offline",
            "--no-session",
            "--no-tools",
            "--no-skills",
            "--no-prompt-templates",
            "--prompt-template",
            "acceptance.md",
            "--model",
            "offline/offline",
            "/acceptance fixture",
        ])
        .args([
            "--system-prompt",
            "system.md",
            "--append-system-prompt",
            "append.md",
            "--append-system-prompt",
            "fixture literal append",
        ])
        .args(if no_context_files {
            vec!["--no-context-files"]
        } else {
            Vec::new()
        })
        .stdin(if piped_stdin.is_some() {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if cfg!(windows) {
        command.env("USERPROFILE", dir.path());
    }
    let mut child = command.spawn().expect("print-entry fixture operation");
    if let Some(text) = piped_stdin {
        let mut stdin = child.stdin.take().expect("print stdin");
        stdin
            .write_all(text)
            .await
            .expect("print-entry fixture operation");
        drop(stdin);
    }
    let mut stdout = child.stdout.take().expect("print stdout");
    let mut stderr = child.stderr.take().expect("print stderr");
    let result = tokio::time::timeout(SAFETY_BOUND, async {
    let (mut connection, _) = listener.accept().await?;
    let mut request = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        let count = connection.read(&mut chunk).await?;
        if count == 0 { return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "request closed before body")); }
        request.extend_from_slice(&chunk[..count]);
        if let Some(end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&request[..end]);
            let length = headers.lines().find_map(|line| line.split_once(':')
                .filter(|(name, _)| name.eq_ignore_ascii_case("content-length")).map(|(_, value)| value.trim()))
                .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "missing content length"))?
                .parse::<usize>().map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
            if request.len() >= end + 4 + length { break; }
        }
    }
    let end = request.windows(4).position(|bytes| bytes == b"\r\n\r\n")
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "missing request headers"))? + 4;
    let payload: serde_json::Value = serde_json::from_slice(&request[end..])
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    let body = concat!(
        "data: {\"id\":\"offline\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"offline\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"offline acceptance\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"offline\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"offline\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    connection.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await?;
    drop(connection);
    let mut output = Vec::new();
    let mut errors = Vec::new();
    let (status, _, _) = tokio::try_join!(child.wait(), stdout.read_to_end(&mut output), stderr.read_to_end(&mut errors))?;
    Ok::<_, std::io::Error>((std::process::Output { status, stdout: output, stderr: errors }, payload))
    }).await;
    let (output, payload) = match result {
        Ok(Ok(result)) => result,
        other => {
            child
                .kill()
                .await
                .expect("kill print after failed bounded operation");
            child
                .wait()
                .await
                .expect("reap print after failed bounded operation");
            let mut err = Vec::new();
            stderr
                .read_to_end(&mut err)
                .await
                .expect("read print diagnostics after exit");
            panic!(
                "print operation failed: {other:?}\nstderr: {}",
                String::from_utf8_lossy(&err)
            );
        }
    };
    drop(listener);
    let messages = payload["messages"].as_array().expect("print messages");
    assert!(
        messages.iter().any(|message| message["role"] == "user"
            && message["content"].as_array().is_some_and(|parts| parts
                .iter()
                .any(|part| part["type"] == "text" && part["text"] == expected_text))),
        "{payload}"
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).expect("print-entry fixture operation"),
        "offline acceptance\n"
    );
    let system = messages
        .iter()
        .find(|message| message["role"] == "system")
        .expect("print-entry fixture operation");
    let system = system["content"]
        .as_str()
        .expect("print-entry fixture operation");
    let custom = system
        .find("fixture custom system")
        .expect("custom system source forwarded");
    let file_append = system
        .find("fixture file append")
        .expect("file append source forwarded");
    let literal_append = system
        .find("fixture literal append")
        .expect("literal append source forwarded");
    assert!(
        custom < file_append && file_append < literal_append,
        "source order preserved"
    );
    // senpi `_rebuildSystemPrompt` uses a `--system-prompt` verbatim (agent-session.ts:3580): no project context either way.
    let _ = no_context_files;
    assert!(
        !system.contains("CONTEXT_FIXTURE_7f29"),
        "a custom system prompt carries no project context"
    );
    String::from_utf8_lossy(&output.stderr).into_owned()
}
