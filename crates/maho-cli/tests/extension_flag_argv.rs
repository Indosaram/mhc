//! Extension on/off flags through the real `mhc` argv path: the parser runs before any extension
//! loads, so these runs check that a switch placed before the prompt keeps the prompt, that
//! `--no-<switch>` and `--<switch>=false` turn a switch off, and that the legacy switches owned
//! by other extensions are effective and unlisted.

use maho_task::settings::{DEPTH_ENV, PARENT_SESSION_ENV, ROOT_SESSION_ENV, TASK_ID_ENV};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const SAFETY_BOUND: std::time::Duration = std::time::Duration::from_secs(60);
const PROMPT: &str = "argv-prompt-5c1e";
const USAGE_HINT: &str = "Notes on delegated work in this session";

struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    /// Every chat-completions request body the loopback model received, in order.
    requests: Vec<serde_json::Value>,
}

impl Run {
    fn prompt_reached_the_model(&self) -> bool {
        self.requests
            .iter()
            .any(|request| request["messages"].to_string().contains(PROMPT))
    }

    fn sent(&self, needle: &str) -> bool {
        self.requests
            .iter()
            .any(|request| request.to_string().contains(needle))
    }

    fn inert_notice(&self, flag: &str) -> bool {
        self.stderr
            .contains(&format!("--{flag} is accepted for compatibility"))
    }
}

/// Runs `mhc` against a loopback model in an isolated home with `args` placed before the prompt.
async fn run_mhc(args: &[&str]) -> Run {
    // Long-term memory off: these runs are about other switches.
    run_mhc_with(args, "{\"memory\":{\"enabled\":false}}\n", "{}")
        .await
        .0
}

/// [`run_mhc`] with the home's `omo.jsonc` and `settings.json` text, and whether a memory lane read
/// the run's transcript: each one first writes the session's reflection journal.
async fn run_mhc_with(args: &[&str], omo_config: &str, settings: &str) -> (Run, bool) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind the loopback model");
    let address = listener.local_addr().expect("loopback address");
    let dir = tempfile::tempdir().expect("temp home");
    std::fs::create_dir_all(dir.path().join(".omo")).expect("project state dir");
    std::fs::write(dir.path().join(".omo/onboarding-completed"), "{}\n")
        .expect("project onboarding marker");
    std::fs::write(dir.path().join(".omo/omo.jsonc"), omo_config).expect("omo config");
    let memory_root = dir.path().join("memory");
    let agent = dir.path().join("agent");
    std::fs::create_dir_all(agent.join("omo-senpi/omo-native")).expect("agent state dir");
    std::fs::write(agent.join("settings.json"), settings).expect("settings");
    std::fs::write(
        agent.join("omo-senpi/omo-native/onboarding-completed"),
        "{}\n",
    )
    .expect("agent onboarding marker");
    std::fs::write(agent.join("models.json"), serde_json::json!({"providers":{"offline":{
        "api":"openai-completions", "baseUrl":format!("http://{address}/v1"), "apiKey":"offline-fixture",
        "models":[{"id":"offline","reasoning":false,"input":["text"],"contextWindow":128000,"maxTokens":4096}]
    }}}).to_string()).expect("models.json");

    let (sender, mut received) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        while let Ok((connection, _)) = listener.accept().await {
            if let Err(error) = answer(connection, &sender).await {
                eprintln!("loopback model: {error}");
            }
        }
    });

    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_mhc"));
    command
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .env("MAHO_CODING_AGENT_DIR", &agent)
        .env(
            maho_memory::identity_layout::MEMORY_ROOT_ENV_VAR,
            &memory_root,
        )
        .env_remove(maho_memory::engine::LANE_ENV)
        .env_remove("MNEMOPI_DATA_DIR")
        .env_remove("__PI_INTERNAL_SPAWN")
        .env_remove("OMO_SENPI_DISABLED")
        .args([
            "--offline",
            "--no-session",
            "--no-context-files",
            "--model",
            "offline/offline",
        ])
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if cfg!(windows) {
        command.env("USERPROFILE", dir.path());
    }
    // A run started from inside a delegated task inherits its nesting depth; at the default
    // `task.max_depth` that depth may not delegate, so the task tools and hint would be missing.
    for lineage in [DEPTH_ENV, TASK_ID_ENV, ROOT_SESSION_ENV, PARENT_SESSION_ENV] {
        command.env_remove(lineage);
    }
    let child = command.spawn().expect("spawn mhc");
    let output = tokio::time::timeout(SAFETY_BOUND, child.wait_with_output())
        .await
        .expect("mhc finished within the safety bound")
        .expect("mhc output");
    server.abort();
    // Each request is recorded before its reply is written, and mhc exits only after reading the
    // reply, so every request it made is already in the channel.
    let mut requests = Vec::new();
    while let Ok(request) = received.try_recv() {
        requests.push(request);
    }
    let journaled = std::fs::read_dir(memory_root.join("agents")).is_ok_and(|stores| {
        stores.flatten().any(|store| {
            std::fs::read_dir(store.path().join("runtime/reflection-sessions"))
                .is_ok_and(|mut journals| journals.next().is_some())
        })
    });
    let run = Run {
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        requests,
    };
    (run, journaled)
}

/// Reads one chat-completions request, records its body, then streams a fixed reply.
async fn answer(
    mut connection: tokio::net::TcpStream,
    sender: &tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
) -> std::io::Result<()> {
    let invalid = |message: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, message);
    let mut request = Vec::new();
    let mut chunk = [0; 4096];
    let body_start = loop {
        let count = connection.read(&mut chunk).await?;
        if count == 0 {
            return Err(invalid("request closed before its body"));
        }
        request.extend_from_slice(&chunk[..count]);
        let Some(end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") else {
            continue;
        };
        let headers = String::from_utf8_lossy(&request[..end]);
        let length = headers
            .lines()
            .find_map(|line| {
                line.split_once(':')
                    .filter(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                    .map(|(_, value)| value.trim().to_owned())
            })
            .ok_or_else(|| invalid("missing content length"))?
            .parse::<usize>()
            .map_err(|_| invalid("bad content length"))?;
        if request.len() >= end + 4 + length {
            break end + 4;
        }
    };
    let payload: serde_json::Value =
        serde_json::from_slice(&request[body_start..]).map_err(|_| invalid("body is not JSON"))?;
    sender
        .send(payload)
        .map_err(|_| invalid("the test stopped listening"))?;
    let body = concat!(
        "data: {\"id\":\"offline\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"offline\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"offline acceptance\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"offline\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"offline\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    connection
        .write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await?;
    connection.flush().await
}

fn assert_normal_reply(run: &Run, label: &str) {
    assert_eq!(run.code, Some(0), "{label}: {}", run.stderr);
    assert!(
        !run.stderr.contains("Unknown option"),
        "{label}: {}",
        run.stderr
    );
    assert!(
        run.prompt_reached_the_model(),
        "{label}: the prompt never reached the model; stderr: {}",
        run.stderr
    );
    assert_eq!(
        run.stdout, "offline acceptance\n",
        "{label}: {}",
        run.stderr
    );
}

/// ulw-loop-and-continuation.md §6.1 test 1: a legacy switch before the prompt is accepted, the
/// prompt still runs, and the switch is reported as having no effect.
#[tokio::test]
async fn a_legacy_switch_before_the_prompt_keeps_the_prompt() {
    // Given a legacy switch placed between -p and the prompt
    let run = run_mhc(&["-p", "--omo-senpi-lsp-disabled", PROMPT]).await;
    // Then the prompt is answered normally and one inert notice is printed
    assert_normal_reply(&run, "--omo-senpi-lsp-disabled");
    assert!(run.inert_notice("omo-senpi-lsp-disabled"), "{}", run.stderr);
}

/// task-integration A18/A19: `--no-omo-task`, `--omo-task=false` and `--no-omo-task-usage-hint`
/// are accepted and switch the delegation tools or their usage hint off.
#[tokio::test]
async fn the_task_switches_turn_off_from_the_command_line() {
    // Given a plain run, which delegates and gets the usage hint
    let baseline = run_mhc(&["-p", PROMPT]).await;
    assert_normal_reply(&baseline, "baseline");
    assert!(baseline.sent(USAGE_HINT), "baseline has the usage hint");

    // When the tools are switched off with the negated form or an explicit false
    for switch in ["--no-omo-task", "--omo-task=false"] {
        let run = run_mhc(&["-p", switch, PROMPT]).await;
        // Then the run succeeds without the delegation tool or its hint
        assert_normal_reply(&run, switch);
        assert!(!run.sent(USAGE_HINT), "{switch}: the usage hint was sent");
        assert!(
            !run.sent("\"name\":\"task\""),
            "{switch}: the task tool was offered"
        );
    }

    // When only the usage hint is switched off
    let run = run_mhc(&["-p", "--no-omo-task-usage-hint", PROMPT]).await;
    // Then the run succeeds without the hint
    assert_normal_reply(&run, "--no-omo-task-usage-hint");
    assert!(!run.sent(USAGE_HINT), "the usage hint was sent");
}

/// Issue #36: a `--no-session` run keeps the memory tools but no lane reads its transcript, and
/// both `--no-memory` and the settings denylist leave the engine out.
#[tokio::test]
async fn an_unsaved_run_starts_no_memory_lane_and_memory_can_be_switched_off() {
    const RECALL: &str = "\"name\":\"recall\"";
    // Given memory on and the harness's --no-session
    let (run, journaled) = run_mhc_with(&["-p", PROMPT], "{}", "{}").await;
    // Then the engine is mounted and its lanes stay closed
    assert_normal_reply(&run, "memory on");
    assert!(run.sent(RECALL), "the recall tool is offered");
    assert!(!journaled, "a memory lane read an unsaved session");

    // When memory is switched off for the run, or in settings
    let denylist = "{\"disabledBuiltinExtensions\":[\"memory\"]}";
    for (args, settings) in [
        (["-p", "--no-memory", PROMPT].as_slice(), "{}"),
        (["-p", PROMPT].as_slice(), denylist),
    ] {
        let (run, journaled) = run_mhc_with(args, "{}", settings).await;
        // Then the prompt is answered without the engine
        assert_normal_reply(&run, settings);
        assert!(!run.sent(RECALL), "{args:?} {settings}: recall was offered");
        assert!(!journaled, "{args:?} {settings}: a memory lane ran");
    }
}

/// The init-deep advisor, onboarding and fallback-architect legacy switches belong to their own
/// extensions: they work, are never called inert, and stay out of `mhc --help`.
#[tokio::test]
async fn owner_registered_legacy_switches_are_effective_and_unlisted() {
    const OWNED: [&str; 3] = [
        "omo-senpi-init-deep-advisor-disabled",
        "omo-senpi-onboarding-disabled",
        "omo-senpi-fallback-architect-disabled",
    ];
    // Given the three owned switches and one inert switch before the prompt
    let mut args = vec!["-p".to_owned()];
    args.extend(OWNED.iter().map(|flag| format!("--{flag}")));
    args.push("--omo-senpi-thread-disabled".to_owned());
    args.push(PROMPT.to_owned());
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let run = run_mhc(&args).await;
    // Then the run succeeds, the inert switch gets its notice and the owned ones get none
    assert_normal_reply(&run, "owned switches");
    assert!(
        run.inert_notice("omo-senpi-thread-disabled"),
        "{}",
        run.stderr
    );
    for flag in OWNED {
        assert!(!run.inert_notice(flag), "{flag}: {}", run.stderr);
    }

    // When the help is printed
    let help = run_mhc(&["--help"]).await;
    // Then extension flags are listed, but none of the owned switches
    assert_eq!(help.code, Some(0), "{}", help.stderr);
    assert!(help.stdout.contains("--omo-task"), "{}", help.stdout);
    for flag in OWNED {
        assert!(
            !help.stdout.contains(flag),
            "{flag} listed: {}",
            help.stdout
        );
    }
}
