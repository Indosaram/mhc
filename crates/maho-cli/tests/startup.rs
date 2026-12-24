use maho_cli::cli::{
    args::{Args, Mode},
    startup::*,
};
use maho_core::project_trust::AppMode;
#[test]
fn cli_model_selection_reports_the_origin_the_profile_gate_reads() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_string_lossy();
    let agent = dir.path().join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    let runtime = maho_core::model_runtime::ModelRuntime::create_sync(
        maho_core::model_runtime::CreateModelRuntimeOptions {
            models_path: Some(dir.path().join("models.json")),
            auth_path: Some(dir.path().join("auth.json")),
            ..Default::default()
        },
    )
    .expect("valid model runtime");
    let settings = maho_core::settings_manager::SettingsManager::create(
        &cwd,
        &agent.to_string_lossy(),
        &cwd,
        false,
    );
    let model = runtime.get_models(None).remove(0);
    let pinned = build_session_options(
        &Args {
            provider: Some(model.provider.clone()),
            model: Some(model.id.clone()),
            ..Default::default()
        },
        &[],
        false,
        &runtime,
        &settings,
    );
    assert_eq!(pinned.options.initial_model_provenance, Some("cli"));
    let scoped = [maho_core::model_resolver::ScopedModel {
        model: model.clone(),
        thinking_level: None,
        thinking_selection: None,
        service_tier: None,
    }];
    assert_eq!(
        build_session_options(&Args::default(), &scoped, false, &runtime, &settings)
            .options
            .initial_model_provenance,
        Some("scoped")
    );
    assert_eq!(
        build_session_options(&Args::default(), &scoped, true, &runtime, &settings)
            .options
            .initial_model_provenance,
        None
    );
}

#[test]
fn mode_selection_respects_explicit_protocols_and_terminal_state() {
    assert_eq!(
        resolve_app_mode(&Args::default(), true, true),
        AppMode::Interactive
    );
    assert_eq!(
        resolve_app_mode(&Args::default(), false, true),
        AppMode::Print
    );
    assert_eq!(
        resolve_app_mode(
            &Args {
                mode: Some(Mode::Rpc),
                print: true,
                ..Default::default()
            },
            false,
            false
        ),
        AppMode::Rpc
    );
    assert_eq!(
        resolve_app_mode(
            &Args {
                mode: Some(Mode::Json),
                ..Default::default()
            },
            true,
            true
        ),
        AppMode::Json
    );
    // A report flag is never interactive: on a terminal the JSON report would otherwise share
    // stdout with first-time setup prompts and the loading indicator.
    assert_eq!(
        resolve_app_mode(
            &Args {
                print_prompt_sizes: true,
                ..Default::default()
            },
            true,
            true
        ),
        AppMode::Print
    );
}
#[test]
fn only_the_terminal_ui_is_refused_on_a_terminal_without_a_console() {
    use AppMode::{Interactive, Json, Print, Rpc};
    let mut refused = Vec::new();
    for mode in [Interactive, Print, Json, Rpc] {
        for (is_tty, has_console) in [(true, true), (true, false), (false, true), (false, false)] {
            if decide(is_tty, has_console, mode).is_err() {
                refused.push((is_tty, has_console, mode));
            }
        }
    }
    assert_eq!(refused, [(true, false, Interactive)]);
    let message = decide(true, false, Interactive).unwrap_err();
    for advice in ["Windows Terminal", "winpty mhc"] {
        assert!(message.contains(advice), "{message}");
    }
}

#[test]
fn commands_that_prompt_on_the_terminal_need_a_console() {
    let mode = |line: &str| {
        let argv: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
        command_app_mode(&argv)
    };
    for line in [
        "config",
        "config --local",
        "config -a",
        "setup",
        "setup --force",
    ] {
        assert_eq!(mode(line), AppMode::Interactive, "{line}");
        assert!(decide(true, false, mode(line)).is_err(), "{line}");
    }
    for line in [
        "",
        "config --help",
        "config import-pi",
        "config --unknown",
        "setup --help",
        "setup --check",
        "setup --unknown",
        "setup --provider anthropic --yes",
        "install source",
        "doctor",
        "hello config",
    ] {
        assert_eq!(mode(line), AppMode::Print, "{line}");
    }
}

#[cfg(windows)]
mod windows {
    use std::process::Stdio;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};

    const BOUND: Duration = Duration::from_secs(120);

    /// Both ends of a pipe with the name mintty gives a terminal, which std's `is_terminal` accepts.
    fn mintty_pipe(stream: &str) -> (NamedPipeServer, std::fs::File) {
        let name = format!(
            r"\\.\pipe\msys-mhc-startup-{}-pty0-{stream}",
            std::process::id()
        );
        let server = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&name)
            .expect("create the pipe");
        let client = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&name)
            .expect("open the pipe");
        assert!(std::io::IsTerminal::is_terminal(&client));
        (server, client)
    }

    #[tokio::test]
    async fn mhc_in_mintty_without_conpty_exits_with_advice_and_draws_nothing() {
        let fx = crate::native_update_support::fixture();
        let cases: [&[&str]; 4] = [&[], &["config"], &["setup"], &["-p", "--resume"]];
        for (index, args) in cases.into_iter().enumerate() {
            let (_keyboard, stdin) = mintty_pipe(&format!("{index}-from-master"));
            let (mut screen, stdout) = mintty_pipe(&format!("{index}-to-master"));
            screen.connect().await.expect("connected");
            let mut command = crate::native_update_support::mhc(
                &fx,
                std::path::Path::new(env!("CARGO_BIN_EXE_mhc")),
            );
            command.args(args).stdin(stdin).stdout(stdout);
            let child = command.spawn().expect("start mhc");
            // It holds this process's copy of the client end, which would keep the pipe open.
            drop(command);
            let output = tokio::time::timeout(BOUND, child.wait_with_output())
                .await
                .expect("mhc exits in time")
                .expect("mhc output");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(1), "{args:?}: {stderr}");
            assert!(stderr.contains("winpty mhc"), "{args:?}: {stderr}");
            let mut byte = [0u8; 1];
            let drawn = tokio::time::timeout(BOUND, screen.read(&mut byte))
                .await
                .expect("the pipe ends");
            assert!(
                match &drawn {
                    Ok(count) => *count == 0,
                    Err(error) => error.kind() == std::io::ErrorKind::BrokenPipe,
                },
                "{args:?}: {drawn:?}"
            );
        }
    }

    /// The real launcher runs this test executable as its payload. The payload makes its standard handles private,
    /// starts a grandchild and ends; the reader of the launcher's output must then see the end. The grandchild echoes on
    /// a socket until the test closes it, so it is alive for exactly as long as the test wants.
    #[test]
    fn a_reader_of_the_launcher_sees_the_end_while_a_grandchild_still_runs() {
        use crate::native_update_support::{copy_file_cheap, fixture, install_versioned, launcher};
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};
        use std::process::Command;
        use std::sync::mpsc;
        const ROLE: &str = "MAHO_STDIO_PROBE_ROLE";
        const ADDRESS: &str = "MAHO_STDIO_PROBE_ADDRESS";
        const EXECUTABLE: &str = "MAHO_STDIO_PROBE_EXECUTABLE";
        const ARGS: [&str; 3] = [
            "--exact",
            "startup::windows::a_reader_of_the_launcher_sees_the_end_while_a_grandchild_still_runs",
            "--nocapture",
        ];
        if let Ok(role) = std::env::var(ROLE) {
            if role == "payload" {
                maho_process_env::std_handles::make_inherited_handles_private()
                    .expect("private standard handles");
                // Not the installed copy: the fixture could not delete that one while it runs.
                let grandchild = Command::new(std::env::var_os(EXECUTABLE).expect("executable"))
                    .args(ARGS)
                    .env(ROLE, "grandchild")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .expect("start the grandchild");
                // It outlives this process on purpose; the test ends it.
                std::mem::forget(grandchild);
            } else {
                let address = std::env::var(ADDRESS).expect("address");
                let mut stream = TcpStream::connect(address).expect("connect");
                let mut reader = stream.try_clone().expect("second handle");
                std::io::copy(&mut reader, &mut stream).expect("echo");
            }
            return;
        }
        let executable = std::env::current_exe().expect("test executable");
        let fx = fixture();
        let package = fx.dir.path().join("package");
        std::fs::create_dir(&package).expect("package directory");
        copy_file_cheap(&executable, &package.join("mhc.exe")).expect("payload");
        copy_file_cheap(
            std::path::Path::new(env!("CARGO_BIN_EXE_mhc-launcher")),
            &package.join("mhc-launcher.exe"),
        )
        .expect("launcher");
        install_versioned(&fx, "1.0.0", &package, None);

        let listener = TcpListener::bind("127.0.0.1:0").expect("listen");
        let address = listener.local_addr().expect("address").to_string();
        let mut started = Command::new(launcher(&fx))
            .args(ARGS)
            .env(ROLE, "payload")
            .env(ADDRESS, address)
            .env(EXECUTABLE, &executable)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start the launcher");
        let (connected, connection) = mpsc::channel();
        std::thread::spawn(move || connected.send(listener.accept()));
        let (mut grandchild, _) = connection
            .recv_timeout(BOUND)
            .expect("the grandchild connects in time")
            .expect("accept");

        let mut stdout = started.stdout.take().expect("piped stdout");
        let (ended, end) = mpsc::channel();
        std::thread::spawn(move || {
            let mut text = String::new();
            ended.send(stdout.read_to_string(&mut text))
        });
        end.recv_timeout(BOUND)
            .expect("the pipe ends although the grandchild runs")
            .expect("read stdout");
        assert!(started.wait().expect("launcher").success());

        grandchild
            .set_read_timeout(Some(BOUND))
            .expect("read timeout");
        grandchild.write_all(b"?").expect("ask the grandchild");
        let mut answer = [0u8; 1];
        grandchild
            .read_exact(&mut answer)
            .expect("the grandchild still runs");
        assert_eq!(&answer, b"?");
    }

    /// The internal roles run before mhc makes its standard handles private, because a detached launch passes them on
    /// as they are. The middle process joins a job like the tool child's: Windows refuses the breakaway otherwise.
    /// The shim has no pid descriptor here, so only the detached command's own streams are checked.
    #[tokio::test]
    async fn a_detached_tool_child_command_keeps_its_stdio() {
        use maho_tool_child::{
            channel::TOOL_CHILD_ROLE_ENV,
            launch_env_names::LAUNCH_SHIM_COMMAND_LINE_ENV,
            windows_job::{WindowsJob, load_kernel32_job},
        };
        const PROBE: &str = "MAHO_DETACHED_STDIO_PROBE";
        if std::env::var_os(PROBE).is_some() {
            let job = WindowsJob::create(load_kernel32_job().expect("kernel32")).expect("job");
            job.assign(std::process::id()).expect("join the job");
            std::process::Command::new(env!("CARGO_BIN_EXE_mhc"))
                .env(TOOL_CHILD_ROLE_ENV, "launch-shim")
                .env(
                    LAUNCH_SHIM_COMMAND_LINE_ENV,
                    r#"cmd.exe /d /c "findstr detached& echo detached-err>&2""#,
                )
                .status()
                .expect("run the launch shim");
            return;
        }
        let mut child =
            tokio::process::Command::new(std::env::current_exe().expect("test executable"))
                .args([
                    "--exact",
                    "startup::windows::a_detached_tool_child_command_keeps_its_stdio",
                    "--nocapture",
                ])
                .env(PROBE, "1")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .expect("start the probe");
        let mut stdin = child.stdin.take().expect("piped stdin");
        stdin
            .write_all(b"detached-in\r\n")
            .await
            .expect("write stdin");
        drop(stdin);
        // Both pipes end only when the detached command is done with them.
        let output = tokio::time::timeout(BOUND, child.wait_with_output())
            .await
            .expect("the command ends in time")
            .expect("probe output");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stdout.contains("detached-in"), "{stdout}\n{stderr}");
        assert!(stderr.contains("detached-err"), "{stdout}\n{stderr}");
    }
}

#[test]
fn auto_title_preserves_context_and_session_override_precedence() {
    let parsed = Args::default();
    assert!(resolve_auto_title_sessions(
        AppMode::Interactive,
        &parsed,
        false,
        &[],
        None
    ));
    assert!(!resolve_auto_title_sessions(
        AppMode::Interactive,
        &parsed,
        true,
        &[],
        Some(true)
    ));
    assert!(!resolve_auto_title_sessions(
        AppMode::Interactive,
        &parsed,
        false,
        &[],
        Some(false)
    ));
    assert!(resolve_auto_title_sessions(
        AppMode::Rpc,
        &parsed,
        false,
        &["auto_title_sessions".to_owned()],
        None
    ));
    assert!(!resolve_auto_title_sessions(
        AppMode::Print,
        &parsed,
        false,
        &[],
        None
    ));
}
#[test]
fn session_creation_flags_reject_conflicts_and_unsafe_ids() {
    assert_eq!(
        validate_fork_flags(&Args {
            fork: Some("source".to_owned()),
            continue_session: true,
            no_session: true,
            ..Default::default()
        })
        .unwrap_err(),
        "--fork cannot be combined with --continue, --no-session"
    );
    for id in ["", "../escape", "-bad", "bad."] {
        assert!(
            validate_session_id_flags(&Args {
                session_id: Some(id.to_owned()),
                ..Default::default()
            })
            .is_err()
        );
    }
    assert!(
        validate_session_id_flags(&Args {
            session_id: Some("a.b_c-2".to_owned()),
            no_session: true,
            ..Default::default()
        })
        .is_ok()
    );
}
#[tokio::test]
async fn prepared_message_uses_real_file_and_keeps_private_input_out_of_title() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("input.txt"), "private").unwrap();
    let mut parsed = Args {
        file_args: vec!["input.txt".to_owned()],
        messages: vec!["question".to_owned(), "next".to_owned()],
        ..Default::default()
    };
    let result = prepare_initial_message(&mut parsed, dir.path(), false, None)
        .await
        .unwrap();
    assert!(result.initial_message.unwrap().contains("private"));
    assert!(result.initial_title_prompt.is_none());
    assert_eq!(parsed.messages, ["next"]);
}
#[test]
fn scoped_startup_model_and_tool_suppression_preserve_explicit_thinking_off() {
    use maho_ai::types::ModelThinkingLevel;
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_string_lossy();
    let runtime = maho_core::model_runtime::ModelRuntime::create_sync(
        maho_core::model_runtime::CreateModelRuntimeOptions {
            models_path: Some(dir.path().join("models.json")),
            auth_path: Some(dir.path().join("auth.json")),
            ..Default::default()
        },
    )
    .expect("valid model runtime");
    let model = runtime.get_models(None).remove(0);
    let settings = maho_core::settings_manager::SettingsManager::create(
        &cwd,
        &dir.path().join("agent").to_string_lossy(),
        &cwd,
        false,
    );
    let scoped = [maho_core::model_resolver::ScopedModel {
        model: model.clone(),
        thinking_level: Some(ModelThinkingLevel::High),
        thinking_selection: None,
        service_tier: Some("priority".to_owned()),
    }];
    let parsed = Args {
        thinking: Some("off".to_owned()),
        no_builtin_tools: true,
        tools: Some(vec!["read".to_owned()]),
        ..Default::default()
    };
    let built = build_session_options(&parsed, &scoped, false, &runtime, &settings);
    assert_eq!(built.options.model.unwrap().id, model.id);
    assert_eq!(built.options.thinking_level, Some(ModelThinkingLevel::Off));
    assert!(matches!(
        built.options.no_tools,
        Some(maho_core::sdk::NoToolsMode::Builtin)
    ));
    assert_eq!(built.options.tools.unwrap(), ["read"]);
    assert!(
        build_session_options(&parsed, &scoped, true, &runtime, &settings)
            .options
            .model
            .is_none()
    );
    let provider_only = Args {
        provider: Some("anthropic".to_owned()),
        ..Default::default()
    };
    let diagnostics =
        build_session_options(&provider_only, &scoped, false, &runtime, &settings).diagnostics;
    assert!(diagnostics.iter().any(|diagnostic| {
        diagnostic.error
            && diagnostic
                .message
                .starts_with("--provider requires --model")
    }));
    let entries = session_model_entries(scoped.to_vec()).unwrap();
    assert_eq!(entries[0].model.id, model.id);
    assert_eq!(
        entries[0].thinking_level,
        Some(maho_ai::types::ThinkingLevel::High)
    );
    assert_eq!(
        entries[0].service_tier,
        Some(maho_ext_api::ServiceTier::Priority)
    );
    let selection = maho_ai::types::ThinkingSelection {
        level: ModelThinkingLevel::Off,
        source: maho_ai::types::ThinkingSelectionSource::Explicit,
        legacy_variant_id: None,
    };
    let off = session_model_entries(vec![maho_core::model_resolver::ScopedModel {
        model,
        thinking_level: Some(ModelThinkingLevel::Off),
        thinking_selection: Some(selection.clone()),
        service_tier: None,
    }])
    .unwrap();
    assert_eq!(off[0].thinking_level, None);
    assert_eq!(off[0].thinking_selection, Some(selection));
}

#[test]
fn startup_theme_respects_terminal_background_and_auto_pairs() {
    use maho_cli::cli::startup_ui::resolve_startup_theme;
    assert_eq!(
        resolve_startup_theme(None, Some("0;15"))
            .expect("light terminal")
            .name,
        "light"
    );
    assert_eq!(
        resolve_startup_theme(None, Some("15;0"))
            .expect("dark terminal")
            .name,
        "dark"
    );
    assert_eq!(
        resolve_startup_theme(Some("light/dark"), Some("0;15"))
            .expect("auto light")
            .name,
        "light"
    );
    assert_eq!(
        resolve_startup_theme(Some("light/dark"), Some("15;0"))
            .expect("auto dark")
            .name,
        "dark"
    );
    assert_eq!(
        resolve_startup_theme(Some("light"), Some("15;0"))
            .expect("explicit light")
            .name,
        "light"
    );
    assert_eq!(
        resolve_startup_theme(Some("missing-theme"), None)
            .expect("pinned dark fallback")
            .name,
        "dark"
    );
}

fn omarchy_style_theme(name: &str) -> String {
    let mut colors = serde_json::Map::new();
    for color in maho_interactive::theme::ThemeColor::ALL {
        colors.insert(color.key().to_owned(), serde_json::json!("foreground"));
    }
    for background in maho_interactive::theme::ThemeBg::ALL {
        colors.insert(background.key().to_owned(), serde_json::json!("background"));
    }
    let mut document = serde_json::Map::new();
    document.insert("name".into(), serde_json::Value::String(name.to_owned()));
    document.insert(
        "vars".into(),
        serde_json::json!({ "foreground": "#a9b1d6", "background": "#1a1b26" }),
    );
    document.insert("colors".into(), serde_json::Value::Object(colors));
    serde_json::Value::Object(document).to_string()
}

#[test]
fn startup_theme_registry_loads_custom_resources_and_reports_fallbacks() {
    use maho_cli::cli::startup_ui::{load_theme_resources, resolve_startup_theme_with_registered};
    use maho_interactive::theme::ColorMode;
    let directory = tempfile::tempdir().expect("custom themes dir");
    std::fs::write(
        directory.path().join("omarchy-system.json"),
        omarchy_style_theme("omarchy-system"),
    )
    .expect("valid custom theme");
    let custom = resolve_startup_theme_with_registered(
        Some("omarchy-system"),
        None,
        directory.path(),
        Vec::new(),
    )
    .expect("resolution");
    assert_eq!(custom.theme.name, "omarchy-system");
    assert!(custom.diagnostics.is_empty());

    let missing = resolve_startup_theme_with_registered(
        Some("absent-theme"),
        None,
        directory.path(),
        Vec::new(),
    )
    .expect("resolution");
    assert_eq!(missing.theme.name, "dark");
    assert!(
        !missing.diagnostics.is_empty(),
        "missing theme diagnostic must not be hidden"
    );

    std::fs::write(directory.path().join("broken.json"), "{ not json")
        .expect("invalid custom theme");
    let broken =
        resolve_startup_theme_with_registered(Some("broken"), None, directory.path(), Vec::new())
            .expect("resolution");
    assert_eq!(broken.theme.name, "dark");
    assert!(
        !broken.diagnostics.is_empty(),
        "invalid theme diagnostic must not be hidden"
    );

    let resource_directory = tempfile::tempdir().expect("resource dir");
    let resource_path = resource_directory.path().join("packaged.json");
    std::fs::write(&resource_path, omarchy_style_theme("packaged")).expect("resource theme");
    let (registered, diagnostics) = load_theme_resources([resource_path], ColorMode::Truecolor);
    assert!(diagnostics.is_empty());
    let packaged =
        resolve_startup_theme_with_registered(Some("packaged"), None, directory.path(), registered)
            .expect("resolution");
    assert_eq!(packaged.theme.name, "packaged");
    assert!(packaged.diagnostics.is_empty());

    // senpi `loadThemes` + `dedupeThemes`: a duplicate name is a collision, a missing path a warning.
    let duplicate_path = resource_directory.path().join("duplicate.json");
    std::fs::write(&duplicate_path, omarchy_style_theme("packaged")).expect("duplicate theme");
    let missing_path = resource_directory.path().join("missing.json");
    let (registered, diagnostics) = load_theme_resources(
        [
            resource_directory.path().join("packaged.json"),
            duplicate_path.clone(),
            missing_path.clone(),
        ],
        ColorMode::Truecolor,
    );
    assert_eq!(registered.len(), 1);
    assert_eq!(diagnostics.len(), 2);
    assert_eq!(diagnostics[0].message, "theme path does not exist");
    assert_eq!(
        diagnostics[0].path.as_deref(),
        Some(missing_path.to_string_lossy().as_ref())
    );
    let collision = diagnostics[1].collision.as_ref().expect("theme collision");
    assert_eq!(collision.name, "packaged");
    assert_eq!(collision.loser_path, duplicate_path.to_string_lossy());
}

#[cfg(unix)]
mod not_utf8 {
    use std::ffi::{OsStr, OsString};
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::process::{Output, Stdio};

    /// Runs mhc with a variable whose value, one whose name and a `PATH` with a folder that is not
    /// UTF-8.
    async fn mhc(args: &[&OsStr]) -> Output {
        let home = tempfile::tempdir().expect("home");
        let agent = home.path().join("agent");
        std::fs::create_dir_all(agent.join("omo-senpi/omo-native")).expect("agent folder");
        std::fs::create_dir(home.path().join(".omo")).expect("state folder");
        for done in [
            home.path().join(".omo/onboarding-completed"),
            agent.join("omo-senpi/omo-native/onboarding-completed"),
        ] {
            std::fs::write(done, "{}\n").expect("onboarding");
        }
        let models = serde_json::json!({"providers": {"offline": {
            "api": "openai-completions", "baseUrl": "http://127.0.0.1:9/v1", "apiKey": "fixture",
            "models": [{"id": "offline", "reasoning": false, "input": ["text"],
                "contextWindow": 128_000, "maxTokens": 4096}]
        }}});
        std::fs::write(agent.join("models.json"), models.to_string()).expect("models");
        let mut path = std::env::var_os("PATH").unwrap_or_default().into_vec();
        path.extend_from_slice(b":/opt/\xff/bin");
        let child = tokio::process::Command::new(env!("CARGO_BIN_EXE_mhc"))
            .args(args)
            .current_dir(home.path())
            .env_clear()
            .env("HOME", home.path())
            .env("MAHO_CODING_AGENT_DIR", &agent)
            .env("PATH", OsString::from_vec(path))
            .env("BAD_VALUE", OsStr::from_bytes(b"\xff"))
            .env(OsStr::from_bytes(b"BAD_NAME_\xff"), "x")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("start mhc");
        tokio::time::timeout(std::time::Duration::from_secs(60), child.wait_with_output())
            .await
            .expect("mhc ended")
            .expect("output")
    }

    #[tokio::test]
    async fn variables_that_are_not_utf8_do_not_stop_mhc() {
        let print = [
            "-p",
            "--offline",
            "--no-session",
            "--model",
            "offline/offline",
            // Answered without a model.
            "/todo help",
        ];
        for args in [&["--version"][..], &print] {
            let args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
            let output = mhc(&args).await;
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(0), "{args:?}: {stderr}");
            assert!(!stderr.contains("panicked"), "{args:?}: {stderr}");
        }
    }

    /// A first start, its host child, and both after a handoff take the same variables: `LC_X` is on the
    /// daemon's list, `DB_PASSWORD` is not, and a name that is not UTF-8 cannot be on it.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn every_host_process_gets_only_allowed_variables_that_are_not_utf8() {
        async fn host(home: &std::path::Path, args: &[&str]) -> Output {
            let child = tokio::process::Command::new(env!("CARGO_BIN_EXE_mhc"))
                .arg("host")
                .args(args)
                .arg("--json")
                .current_dir(home)
                .env_clear()
                .env("HOME", home)
                .env("MAHO_CODING_AGENT_DIR", home.join("agent"))
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env("LC_X", OsStr::from_bytes(b"\xff"))
                .env("DB_PASSWORD", OsStr::from_bytes(b"p\xff"))
                .env(OsStr::from_bytes(b"LC_\xff"), "x")
                .stdin(Stdio::null())
                .output();
            tokio::time::timeout(std::time::Duration::from_secs(90), child)
                .await
                .expect("the host command ended")
                .expect("run the host command")
        }
        /// The environments of the supervisor a host command named and of its children.
        fn environments(output: &Output) -> Result<Vec<Vec<Vec<u8>>>, String> {
            let failed = || format!("{output:?}");
            let reply: serde_json::Value =
                serde_json::from_slice(&output.stdout).map_err(|_| failed())?;
            let pid = reply["pid"].as_u64().ok_or_else(failed)?;
            let pid = u32::try_from(pid).map_err(|_| failed())?;
            let children = crate::session_runtime_worker::children(pid);
            if children.is_empty() {
                return Err(format!("no host child: {}", failed()));
            }
            [pid]
                .into_iter()
                .chain(children)
                .map(|pid| -> Result<Vec<Vec<u8>>, String> {
                    let environment = std::fs::read(format!("/proc/{pid}/environ"))
                        .map_err(|error| format!("{pid}: {error}"))?;
                    let entries = environment.split(|byte| *byte == 0);
                    Ok(entries.map(<[u8]>::to_vec).collect())
                })
                .collect()
        }
        let home = tempfile::tempdir().expect("home");
        std::fs::create_dir(home.path().join("agent")).expect("agent folder");
        let started = environments(&host(home.path(), &["ensure"]).await);
        // A development build has no engine version that could be ordered against the running host's.
        let handoff = host(home.path(), &["handoff", "--allow-downgrade"]).await;
        let replaced = environments(&handoff);
        // Before any check, so that a failed one leaves no host behind.
        let stopped = host(home.path(), &["stop", "--force"]).await;
        for environments in [started, replaced] {
            for environment in environments.expect("a ready host and its child") {
                assert!(environment.contains(&b"LC_X=\xff".to_vec()));
                assert!(!environment.iter().any(|entry| {
                    entry.starts_with(b"DB_PASSWORD=") || entry.starts_with(b"LC_\xff=")
                }));
            }
        }
        assert!(stopped.status.success(), "{stopped:?}");
    }

    #[tokio::test]
    async fn an_argument_that_is_not_utf8_is_named() {
        let output = mhc(&[OsStr::new("-p"), OsStr::from_bytes(b"a\xffb")]).await;
        assert_eq!(output.status.code(), Some(2));
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            "Argument 2 is not valid UTF-8: a\u{FFFD}b\n"
        );
    }
}
