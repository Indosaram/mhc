use maho_tools::{bash::*, bash_executor::*, definition::*};
use serde_json::json;
use std::{
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

struct Chunks(Vec<Vec<u8>>);

#[cfg(unix)]
#[tokio::test]
async fn core_shell_without_env_provider_preserves_machine_path_with_hook() {
    let machine = maho_tools::machine::create_tool_machine(None, None);
    let mut options = maho_tools::bash_core::CoreBashToolOptions::new(machine);
    options.spawn_hook = Some(Arc::new(Ok));
    let tool = maho_tools::bash_core::create_core_bash_tool_definition(".".into(), options);
    let output = (tool.execute)(ToolCall {
        id: "core-inherited-path",
        params: json!({"command":"printf '%s' \"$PATH\""}),
        signal: AbortSignal::default(),
        on_update: None,
        context: None,
    })
    .await
    .expect("core shell executes with its machine environment");
    assert_eq!(
        output.structured_content.unwrap()["output"],
        std::env::var("PATH").unwrap()
    );
}

struct FailingExecution;

impl BashOperations for FailingExecution {
    fn exec<'a>(
        &'a self,
        _: &'a str,
        _: &'a Path,
        options: BashExecOptions,
    ) -> ToolFuture<'a, BashExit> {
        Box::pin(async move {
            (options.on_data)(b"output", BashStream::Stdout)?;
            Err(ToolError::Message("execution_failure_token".to_owned()))
        })
    }
}

#[tokio::test]
async fn execution_error_survives_output_finalization_failure() {
    let tool = create_bash_tool_definition(
        ".".into(),
        BashToolOptions {
            operations: Some(Arc::new(FailingExecution)),
            ..Default::default()
        },
    );
    let error = (tool.execute)(ToolCall {
        id: "execution-and-output-failure",
        params: json!({"command":"ignored"}),
        signal: AbortSignal::default(),
        on_update: Some(Arc::new(|update| {
            if update.content.is_empty() {
                Ok(())
            } else {
                Err(ToolError::Message("output_failure_token".to_owned()))
            }
        })),
        context: None,
    })
    .await
    .expect_err("execution and output finalization must fail");
    let message = error.to_string();
    assert!(message.contains("execution_failure_token"), "{message}");
    assert!(message.contains("output_failure_token"), "{message}");
    assert!(matches!(
        &error,
        ToolError::ExecutionAndFinalization {
            execution,
            finalization,
        } if matches!(execution.as_ref(), ToolError::Message(value) if value == "execution_failure_token")
            && matches!(finalization.as_ref(), ToolError::Message(value) if value == "output_failure_token")
    ));
}

struct ReentrantChunks(Arc<Mutex<Option<maho_tools::shell_operations::BashDataCallback>>>);

impl BashOperations for ReentrantChunks {
    fn exec<'a>(
        &'a self,
        _: &'a str,
        _: &'a Path,
        options: BashExecOptions,
    ) -> ToolFuture<'a, BashExit> {
        Box::pin(async move {
            *self.0.lock().expect("callback lock") = Some(options.on_data.clone());
            (options.on_data)(b"first", BashStream::Stdout)?;
            Ok(BashExit { exit_code: Some(0) })
        })
    }
}

#[tokio::test]
async fn output_observer_can_reenter_the_output_callback() {
    let (done, result) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let outcome = runtime.block_on(async {
            let on_data = Arc::new(Mutex::new(None));
            let callback = Arc::clone(&on_data);
            let reentered = AtomicBool::new(false);
            let tool = create_bash_tool_definition(
                ".".into(),
                BashToolOptions {
                    operations: Some(Arc::new(ReentrantChunks(on_data))),
                    ..Default::default()
                },
            );
            (tool.execute)(ToolCall {
                id: "reentrant-output",
                params: json!({"command":"ignored"}),
                signal: AbortSignal::default(),
                on_update: Some(Arc::new(move |result| {
                    if !result.content.is_empty() && !reentered.swap(true, Ordering::SeqCst) {
                        let on_data = callback.lock().unwrap().clone().unwrap();
                        on_data(b"second", BashStream::Stdout)?;
                    }
                    Ok(())
                })),
                context: None,
            })
            .await
        });
        let _ = done.send(outcome);
    });
    let output = tokio::time::timeout(std::time::Duration::from_secs(2), result)
        .await
        .expect("reentrant callback must not deadlock")
        .expect("worker reports result")
        .expect("shell succeeds");
    assert_eq!(output.structured_content.unwrap()["output"], "firstsecond");
}

impl BashOperations for Chunks {
    fn exec<'a>(
        &'a self,
        _: &'a str,
        _: &'a Path,
        options: BashExecOptions,
    ) -> ToolFuture<'a, BashExit> {
        Box::pin(async move {
            for chunk in &self.0 {
                (options.on_data)(chunk, maho_tools::bash::BashStream::Stdout)?;
            }
            Ok(BashExit { exit_code: Some(0) })
        })
    }
}

#[tokio::test]
async fn executor_sanitizes_and_flushes_split_utf8() {
    let chunks = Chunks(vec![
        b"\x1b[31mred\x1b[0m\r\n\0".to_vec(),
        vec![0xed, 0x95],
        vec![0x9c],
        vec![0xe2],
    ]);
    let observed = Arc::new(Mutex::new(String::new()));
    let callback_output = Arc::clone(&observed);
    let result = execute_bash_with_operations(
        "ignored",
        Path::new("."),
        &chunks,
        BashExecutorOptions {
            on_chunk: Some(Arc::new(move |text| {
                callback_output.lock().unwrap().push_str(text);
                Ok(())
            })),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(result.output, "red\n한\u{fffd}");
    assert_eq!(*observed.lock().unwrap(), result.output);
    assert_eq!(result.exit_code, Some(0));
}

#[tokio::test]
async fn executor_strips_every_ansi_sequence_like_upstream() {
    let result = execute_bash_with_operations(
        "ignored",
        Path::new("."),
        &Chunks(vec![
            "\x1bcdone \u{9b}31mred\x1b]52;c;data\x07!"
                .as_bytes()
                .to_vec(),
        ]),
        BashExecutorOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(result.output, "done red!");
}

#[tokio::test]
async fn shell_flushes_final_update_and_full_spill() {
    let data = "x".repeat(60_000);
    let updates = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&updates);
    let tool = create_bash_tool_definition(
        ".".into(),
        BashToolOptions {
            operations: Some(Arc::new(Chunks(vec![data.as_bytes().to_vec()]))),
            ..Default::default()
        },
    );
    let result = (tool.execute)(ToolCall {
        id: "spill",
        params: json!({"command":"ignored"}),
        signal: AbortSignal::default(),
        on_update: Some(Arc::new(move |result| {
            captured.lock().unwrap().push(result);
            Ok(())
        })),
        context: None,
    })
    .await
    .unwrap();
    let updates = updates.lock().unwrap();
    assert!(updates[0].content.is_empty());
    let final_update = updates.last().unwrap();
    let path = final_update.details.as_ref().unwrap()["fullOutputPath"]
        .as_str()
        .unwrap();
    assert_eq!(std::fs::read_to_string(path).unwrap(), data);
    assert_eq!(result.details.as_ref().unwrap()["fullOutputPath"], path);
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn observer_error_cleans_spill() {
    let path = Arc::new(Mutex::new(None));
    let captured = Arc::clone(&path);
    let tool = create_bash_tool_definition(
        ".".into(),
        BashToolOptions {
            operations: Some(Arc::new(Chunks(vec![vec![b'x'; 60_000]]))),
            ..Default::default()
        },
    );
    let error = (tool.execute)(ToolCall {
        id: "observer",
        params: json!({"command":"ignored"}),
        signal: AbortSignal::default(),
        on_update: Some(Arc::new(move |result| {
            if let Some(details) = result.details {
                *captured.lock().unwrap() = details["fullOutputPath"].as_str().map(str::to_owned);
                return Err(ToolError::Message("observer failed".into()));
            }
            Ok(())
        })),
        context: None,
    })
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "observer failed");
    assert!(!Path::new(path.lock().unwrap().as_ref().unwrap()).exists());
}

#[tokio::test]
async fn executor_observer_error_propagates() {
    let error = execute_bash_with_operations(
        "ignored",
        Path::new("."),
        &Chunks(vec![vec![b'x'; 60_000]]),
        BashExecutorOptions {
            on_chunk: Some(Arc::new(|_| {
                Err(ToolError::Message("observer failed".into()))
            })),
            ..Default::default()
        },
    )
    .await
    .err()
    .unwrap();
    assert_eq!(error.to_string(), "observer failed");
}

#[test]
fn timeout_rejects_invalid_or_overflowing_values() {
    for seconds in [0.0, -1.0, f64::INFINITY, f64::NAN, 2_147_483.648] {
        assert!(resolve_timeout_ms(Some(seconds)).is_err());
    }
    assert_eq!(
        resolve_timeout_ms(Some(0.5)).unwrap().unwrap().as_millis(),
        500
    );
}

#[tokio::test(start_paused = true)]
async fn executor_bounds_unsettled_async_observer() {
    let result = execute_bash_with_operations(
        "ignored",
        Path::new("."),
        &Chunks(vec![b"output".to_vec()]),
        BashExecutorOptions {
            on_chunk_async: Some(Arc::new(|_| Box::pin(std::future::pending()))),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        result.err().unwrap().to_string(),
        "Bash output callback did not settle within 5000ms"
    );
}

#[tokio::test]
async fn executor_awaits_async_observer_signal() {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let receiver = Arc::new(Mutex::new(Some(receiver)));
    let (started, observed) = tokio::sync::oneshot::channel();
    let started = Arc::new(Mutex::new(Some(started)));
    let options = BashExecutorOptions {
        on_chunk_async: Some(Arc::new(move |_| {
            let receiver = receiver.lock().unwrap().take().unwrap();
            let started = started.lock().unwrap().take().unwrap();
            Box::pin(async move {
                started.send(()).unwrap();
                receiver.await.unwrap();
                Ok(())
            })
        })),
        ..Default::default()
    };
    let execution = tokio::spawn(async move {
        execute_bash_with_operations(
            "ignored",
            Path::new("."),
            &Chunks(vec![b"output".to_vec()]),
            options,
        )
        .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(1), observed)
        .await
        .unwrap()
        .unwrap();
    assert!(!execution.is_finished());
    sender.send(()).unwrap();
    assert_eq!(execution.await.unwrap().unwrap().output, "output");
}

#[cfg(unix)]
#[test]
fn stdin_launch_script_runs_the_command_and_leaves_it_the_input() {
    use std::io::Write;
    let long = "x".repeat(5000);
    for (command, input, expected, code) in [
        ("exit 7", "", String::new(), 7),
        (
            "printf '%s\\n' \"it's\" '\"$HOME\" `x`'\ncat <<'EOF'\ntwo $words\nEOF",
            "",
            "it's\n\"$HOME\" `x`\ntwo $words\n".to_owned(),
            0,
        ),
        (
            "read -r line; echo \"got $line\"",
            "typed\n",
            "got typed\n".to_owned(),
            0,
        ),
        (&*format!("echo {long}"), "", format!("{long}\n"), 0),
    ] {
        let script = maho_tools::shell::stdin_launch_script(command);
        // A terminal cuts longer lines.
        assert!(script.lines().all(|line| line.len() < 4096));
        let mut child = std::process::Command::new("bash")
            .arg("-s")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("bash");
        let mut stdin = child.stdin.take().expect("stdin");
        // One write, so nothing depends on when the command starts; `exit 7` may close it early.
        stdin
            .write_all(format!("{script}{input}").as_bytes())
            .expect("write");
        drop(stdin);
        let output = child.wait_with_output().expect("exit");
        assert_eq!(String::from_utf8_lossy(&output.stdout), expected);
        assert_eq!(output.status.code(), Some(code));
    }
}

#[cfg(not(windows))]
#[tokio::test]
async fn powershell_config_is_windows_only() {
    let error = maho_tools::powershell::get_powershell_config()
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "The powershell tool is only available on Windows."
    );
}

#[test]
fn spawn_context_starts_from_the_injected_shell_env() {
    let shell_env: ShellEnvProvider = Arc::new(|| {
        [
            ("PATH".to_owned(), "/agent/bin:/usr/bin".to_owned()),
            ("PI_SESSION_ID".to_owned(), "stale".to_owned()),
        ]
        .into_iter()
        .collect()
    });
    let context = resolve_spawn_context(
        "true".into(),
        ".".into(),
        None,
        true,
        None,
        Some(&shell_env),
    )
    .unwrap();
    assert_eq!(
        context.env.get("PATH").map(String::as_str),
        Some("/agent/bin:/usr/bin")
    );
    assert!(!context.env.contains_key("PI_SESSION_ID"));
}

fn secret_shell_env() -> ShellEnvProvider {
    Arc::new(|| {
        [
            ("PATH", "/usr/bin"),
            ("HOME", "/home/u"),
            ("SSH_AUTH_SOCK", "/tmp/agent"),
            ("FOO", "y"),
            ("GITHUB_TOKEN", "x"),
            ("MY_API_KEY", "k"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
    })
}

struct EnvCapture(Arc<Mutex<Option<std::collections::BTreeMap<String, String>>>>);
impl BashOperations for EnvCapture {
    fn exec<'a>(
        &'a self,
        _: &'a str,
        _: &'a Path,
        options: BashExecOptions,
    ) -> ToolFuture<'a, BashExit> {
        Box::pin(async move {
            *self.0.lock().expect("test") = Some(options.env.unwrap_or_default());
            Ok(BashExit { exit_code: Some(0) })
        })
    }
}

async fn spawned_env(options: BashToolOptions) -> std::collections::BTreeMap<String, String> {
    let captured = Arc::new(Mutex::new(None));
    let tool = create_bash_tool_definition(
        ".".into(),
        BashToolOptions {
            operations: Some(Arc::new(EnvCapture(Arc::clone(&captured)))),
            shell_env: Some(secret_shell_env()),
            ..options
        },
    );
    (tool.execute)(ToolCall {
        id: "env",
        params: json!({"command":"true"}),
        signal: AbortSignal::default(),
        on_update: None,
        context: None,
    })
    .await
    .expect("test");
    captured.lock().expect("test").take().expect("test")
}

#[tokio::test]
async fn spawn_context_scrubs_secrets_when_passthrough_is_set() {
    let env = spawned_env(BashToolOptions {
        env_passthrough: Some(vec![]),
        ..Default::default()
    })
    .await;
    assert!(!env.contains_key("GITHUB_TOKEN") && !env.contains_key("MY_API_KEY"));
    for key in ["PATH", "HOME", "SSH_AUTH_SOCK", "FOO"] {
        assert!(env.contains_key(key), "{key} must survive");
    }
    let kept = spawned_env(BashToolOptions {
        env_passthrough: Some(vec!["GITHUB_TOKEN".into()]),
        ..Default::default()
    })
    .await;
    assert_eq!(kept.get("GITHUB_TOKEN").map(String::as_str), Some("x"));
    assert!(!kept.contains_key("MY_API_KEY"));
    let unscrubbed = spawned_env(BashToolOptions::default()).await;
    assert!(unscrubbed.contains_key("GITHUB_TOKEN"));
}

#[tokio::test]
async fn spawn_hook_cannot_reintroduce_scrubbed_secrets() {
    let hook: BashSpawnHook = Arc::new(|mut context| {
        context
            .env
            .insert("GITHUB_TOKEN".into(), "from-hook".into());
        Ok(context)
    });
    let env = spawned_env(BashToolOptions {
        env_passthrough: Some(vec![]),
        spawn_hook: Some(hook),
        ..Default::default()
    })
    .await;
    assert!(!env.contains_key("GITHUB_TOKEN"));
}

/// Both reach the command as this process has them, or not at all: `DATA` is no secret, `DB_PASSWORD` is.
#[cfg(unix)]
#[tokio::test]
async fn a_value_that_is_not_utf8_reaches_bash_unless_its_name_is_scrubbed() {
    use maho_support::test_env::{has_not_utf8_variables, report_command};
    if !has_not_utf8_variables(concat!(
        module_path!(),
        "::a_value_that_is_not_utf8_reaches_bash_unless_its_name_is_scrubbed"
    )) {
        return;
    }
    let run = |env_passthrough: Option<Vec<String>>| async move {
        let tool = create_bash_tool_definition(
            ".".into(),
            BashToolOptions {
                env_passthrough,
                ..Default::default()
            },
        );
        let result = (tool.execute)(ToolCall {
            id: "not-utf8",
            params: json!({"command": report_command("DATA", "DB_PASSWORD")}),
            signal: AbortSignal::default(),
            on_update: None,
            context: None,
        })
        .await
        .expect("bash ran");
        result.structured_content.expect("structured result")["output"].clone()
    };
    assert_eq!(run(Some(vec![])).await, "data|none");
    assert_eq!(
        run(Some(vec!["DB_PASSWORD".into()])).await,
        "data|p\u{fffd}"
    );
    let names = maho_support::non_utf8_env(|_| true);
    assert!(names.iter().any(|(name, _)| name == "DATA"));
    assert!(names.iter().all(|(name, _)| !name.starts_with("NAME_")));
}

/// A spawn hook and `process_env::delete` remove by name, so they must reach a value that no text
/// environment holds.
#[cfg(unix)]
#[tokio::test]
async fn a_removal_wins_over_a_value_that_is_not_utf8() {
    use maho_support::test_env::{has_not_utf8_variables, report_command};
    if !has_not_utf8_variables(concat!(
        module_path!(),
        "::a_removal_wins_over_a_value_that_is_not_utf8"
    )) {
        return;
    }
    let run = |hook: Option<BashSpawnHook>, command: String| async move {
        let tool = create_bash_tool_definition(
            ".".into(),
            BashToolOptions {
                env_passthrough: Some(vec![]),
                spawn_hook: hook,
                ..Default::default()
            },
        );
        let result = (tool.execute)(ToolCall {
            id: "removal",
            params: json!({"command": command}),
            signal: AbortSignal::default(),
            on_update: None,
            context: None,
        })
        .await
        .expect("bash ran");
        result.structured_content.expect("structured result")["output"].clone()
    };
    let report = || report_command("DATA", "DB_PASSWORD");
    let keep: BashSpawnHook = Arc::new(Ok);
    assert_eq!(run(Some(keep), report()).await, "data|none");
    let remove: BashSpawnHook = Arc::new(|mut context| {
        assert!(context.env.remove("DATA").is_some());
        Ok(context)
    });
    assert_eq!(run(Some(remove), report()).await, "none|none");
    let replace: BashSpawnHook = Arc::new(|mut context| {
        context.env.insert("DATA".into(), "text".into());
        Ok(context)
    });
    let print = "printf %s \"$DATA\"".to_owned();
    assert_eq!(run(Some(replace), print).await, "text");
    maho_support::process_env::delete("DATA");
    assert_eq!(run(None, report()).await, "none|none");
}
