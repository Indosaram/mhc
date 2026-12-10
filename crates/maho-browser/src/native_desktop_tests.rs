use super::*;
use base64::Engine as _;
use std::io::{BufRead, BufReader, Write};
use std::sync::atomic::AtomicUsize;

const WAIT: Duration = Duration::from_secs(10);

/// A scripted engine speaking the stdio protocol from an in-process thread.
struct FakeEngine {
    requests: mpsc::Receiver<(String, Value)>,
    exited: mpsc::Receiver<()>,
    launches: Arc<AtomicUsize>,
    suspended: Arc<AtomicBool>,
}

impl FakeEngine {
    fn methods(&self) -> Vec<String> {
        self.drain().into_iter().map(|(method, _)| method).collect()
    }

    fn drain(&self) -> Vec<(String, Value)> {
        self.requests.try_iter().collect()
    }
}

fn status(suspended: bool) -> Value {
    json!({
        "suspended": suspended,
        "globalLive": true,
        "hostRelayLive": false,
        "heartbeatFresh": true,
        "stopPath": "global",
        "reason": if suspended { Some("stop chord pressed") } else { None },
    })
}

fn serve(
    input: impl std::io::Read,
    mut output: impl Write,
    requests: &mpsc::Sender<(String, Value)>,
    suspended: &AtomicBool,
    failing: &[&str],
) {
    for line in BufReader::new(input).lines() {
        let Ok(line) = line else { break };
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let method = message["method"].as_str().unwrap_or_default().to_owned();
        let _ = requests.send((method.clone(), message["params"].clone()));
        let Some(id) = message.get("id").cloned() else {
            continue;
        };
        let reply = if failing.contains(&method.as_str()) {
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32_002, "message": "input failed"}})
        } else {
            let result = match method.as_str() {
                "engine.hello" => {
                    json!({"protocolVersion": "1", "engineVersion": "test", "buildSha": "", "abi": "senpi-desktop/1"})
                }
                "session.open" => {
                    json!({"capabilities": {"backend": "fake"}, "resumeToken": "token-1"})
                }
                "stopPath.stop" => {
                    suspended.store(true, Ordering::SeqCst);
                    status(true)
                }
                "stopPath.resume" => {
                    suspended.store(false, Ordering::SeqCst);
                    status(false)
                }
                "stopPath.start" | "stopPath.status" => status(suspended.load(Ordering::SeqCst)),
                "capture" => json!({
                    "mode": "inline-png",
                    "data": base64::engine::general_purpose::STANDARD.encode(b"\x89PNG fake"),
                    "width": 4,
                    "height": 3,
                    "frameId": "frame-1",
                    "target": "desktop",
                }),
                _ => Value::Null,
            };
            json!({"jsonrpc": "2.0", "id": id, "result": result})
        };
        if writeln!(output, "{reply}")
            .and_then(|()| output.flush())
            .is_err()
        {
            break;
        }
    }
}

fn fake_engine(failing: &'static [&'static str]) -> (EngineLauncher, FakeEngine) {
    let (request_sender, requests) = mpsc::channel();
    let (exit_sender, exited) = mpsc::channel();
    let launches = Arc::new(AtomicUsize::new(0));
    let suspended = Arc::new(AtomicBool::new(false));
    let counter = Arc::clone(&launches);
    let latch = Arc::clone(&suspended);
    let launcher: EngineLauncher = Arc::new(move |_path: &Path| -> Result<EngineIo, String> {
        counter.fetch_add(1, Ordering::SeqCst);
        let (engine_in, host_out) = std::io::pipe().map_err(|error| error.to_string())?;
        let (host_in, engine_out) = std::io::pipe().map_err(|error| error.to_string())?;
        let requests = request_sender.clone();
        let exited = exit_sender.clone();
        let latch = Arc::clone(&latch);
        std::thread::spawn(move || {
            serve(engine_in, engine_out, &requests, &latch, failing);
            let _ = exited.send(());
        });
        Ok(EngineIo {
            input: Box::new(host_out),
            output: Box::new(BufReader::new(host_in)),
            child: None,
        })
    });
    (
        launcher,
        FakeEngine {
            requests,
            exited,
            launches,
            suspended,
        },
    )
}

struct Fixture {
    desktop: NativeDesktop,
    engine: FakeEngine,
    session_dir: tempfile::TempDir,
    _engine_file: tempfile::TempDir,
}

fn fixture(section: Value, failing: &'static [&'static str]) -> Fixture {
    let engine_file = tempfile::tempdir().expect("tempdir");
    let engine_path = engine_file.path().join(engine_file_name());
    std::fs::write(&engine_path, b"").expect("engine stand-in");
    let mut section = section;
    section["engine_path"] = json!(engine_path);
    let (launcher, engine) = fake_engine(failing);
    let config = ComputerConfig {
        load: Arc::new(move |_: &Path| -> Result<Option<Value>, Vec<String>> {
            Ok(Some(section.clone()))
        }),
        executable_dir: None,
        launcher,
        host_supported: true,
    };
    Fixture {
        desktop: NativeDesktop::new(config, Path::new("/tmp")),
        engine,
        session_dir: tempfile::tempdir().expect("tempdir"),
        _engine_file: engine_file,
    }
}

fn turn_on(fixture: &mut Fixture) {
    let reply = fixture
        .desktop
        .command("on", Some(fixture.session_dir.path()));
    assert!(matches!(reply, CommandReply::Info(_)), "{reply:?}");
}

#[test]
fn disabled_computer_use_explains_the_key_and_starts_nothing() {
    // Given computer.enabled is false
    let mut fixture = fixture(json!({"enabled": false}), &[]);
    // When the user runs /computer on
    let reply = fixture.desktop.command("on", None);
    // Then one warning names the key, no engine starts and the native backend is refused
    assert!(
        matches!(&reply, CommandReply::Warning(text) if text.contains("computer.enabled")),
        "{reply:?}"
    );
    assert_eq!(fixture.engine.launches.load(Ordering::SeqCst), 0);
    let refused = fixture.desktop.run("screenshot", &json!({}));
    assert!(refused.is_err_and(|error| error.contains("computer.enabled")));
}

#[test]
fn turning_on_opens_the_engine_session_in_order() {
    // Given a fake engine and default settings
    let mut fixture = fixture(json!({}), &[]);
    // When the user runs /computer on
    turn_on(&mut fixture);
    // Then hello, session.open and stopPath.start reach the engine, in that order
    let requests = fixture.engine.drain();
    let methods: Vec<&str> = requests.iter().map(|(method, _)| method.as_str()).collect();
    assert_eq!(methods, ["engine.hello", "session.open", "stopPath.start"]);
    let open = &requests[1].1;
    assert_eq!(open["display"], json!("all"));
    let audit = PathBuf::from(open["auditPath"].as_str().expect("audit path"));
    assert!(audit.starts_with(fixture.session_dir.path()));
    assert!(audit.ends_with(AUDIT_FILE_NAME));
    assert_eq!(requests[2].1["chord"], json!(default_stop_chord()));
    assert!(fixture.desktop.is_on());
}

#[test]
fn audit_off_sends_no_audit_path() {
    // Given computer.audit_log.enabled is false
    let mut fixture = fixture(json!({"audit_log": {"enabled": false}}), &[]);
    // When computer use is turned on
    turn_on(&mut fixture);
    // Then session.open carries no audit path
    let requests = fixture.engine.drain();
    let open = requests
        .iter()
        .find(|(method, _)| method == "session.open")
        .map(|(_, params)| params.clone())
        .expect("session.open");
    assert!(open.get("auditPath").is_none(), "{open}");
}

#[test]
fn input_reaches_the_engine_until_the_user_stops_it() {
    // Given computer use is on
    let mut fixture = fixture(json!({}), &[]);
    turn_on(&mut fixture);
    fixture.engine.drain();
    // When the agent clicks
    fixture
        .desktop
        .run("click", &json!({"x": 1, "y": 2}))
        .expect("click");
    // Then the engine receives the click with those coordinates
    let click = fixture
        .engine
        .drain()
        .into_iter()
        .find(|(method, _)| method == "click")
        .map(|(_, params)| params)
        .expect("click request");
    assert_eq!((&click["x"], &click["y"]), (&json!(1.0), &json!(2.0)));

    // Given the engine reports a latched stop
    fixture.engine.suspended.store(true, Ordering::SeqCst);
    // When the agent clicks again
    let refused = fixture.desktop.run("click", &json!({"x": 1, "y": 2}));
    // Then the click is refused as a user stop and never sent, while screenshots still work
    assert_eq!(refused.err().as_deref(), Some(USER_STOPPED));
    assert!(!fixture.engine.methods().contains(&"click".to_owned()));
    let shot = fixture
        .desktop
        .run("screenshot", &json!({}))
        .expect("screenshot");
    assert_eq!(shot.image_png.as_deref(), Some(&b"\x89PNG fake"[..]));
}

#[test]
fn only_the_user_resumes_a_latched_stop() {
    // Given a latched stop
    let mut fixture = fixture(json!({}), &[]);
    turn_on(&mut fixture);
    fixture.engine.suspended.store(true, Ordering::SeqCst);
    // When the agent tries every kind of action
    for (action, params) in [
        ("click", json!({"x": 1, "y": 1})),
        ("type", json!({"text": "a"})),
        ("key", json!({"keys": "ctrl+s"})),
        ("status", json!({})),
        ("screenshot", json!({})),
    ] {
        let _ = fixture.desktop.run(action, &params);
    }
    let _ = fixture
        .desktop
        .run_cua(&json!({"action": "click", "x": 1, "y": 1}));
    // Then no resume is ever sent
    assert!(
        !fixture
            .engine
            .methods()
            .contains(&"stopPath.resume".to_owned())
    );
    // When the user runs /computer resume
    let reply = fixture.desktop.command("resume", None);
    // Then exactly one resume carries the session's token
    assert!(matches!(reply, CommandReply::Info(_)), "{reply:?}");
    let resumes: Vec<Value> = fixture
        .engine
        .drain()
        .into_iter()
        .filter(|(method, _)| method == "stopPath.resume")
        .map(|(_, params)| params)
        .collect();
    assert_eq!(resumes, [json!({"token": "token-1"})]);
}

#[test]
fn a_stop_survives_off_and_on() {
    // Given the user stopped input and turned computer use off
    let mut fixture = fixture(json!({}), &[]);
    turn_on(&mut fixture);
    fixture.desktop.command("stop", None);
    fixture.desktop.command("off", None);
    fixture.engine.suspended.store(false, Ordering::SeqCst);
    // When computer use is turned on again
    turn_on(&mut fixture);
    // Then input is still refused
    let refused = fixture.desktop.run("click", &json!({"x": 1, "y": 1}));
    assert_eq!(refused.err().as_deref(), Some(USER_STOPPED));
}

#[test]
fn permission_tiers_split_reads_from_input() {
    let tiers = |params: Value| -> Vec<String> {
        computer_permission(&params, true)
            .into_iter()
            .flat_map(|request| {
                assert_eq!(request.permission, "computer");
                request.patterns
            })
            .collect()
    };
    assert_eq!(tiers(json!({"action": "screenshot"})), ["read"]);
    assert_eq!(tiers(json!({"action": "click"})), ["exec"]);
    assert_eq!(tiers(json!({})), ["exec"]);
    assert!(
        computer_permission(&json!({"action": "click", "backend": "browser"}), true).is_empty()
    );
    assert_eq!(
        cua_permission(&json!({"action": "wait"}))[0].patterns,
        ["read"]
    );
    assert_eq!(
        cua_permission(&json!({"action": "batch"}))[0].patterns,
        ["exec"]
    );
}

#[test]
fn computer_actions_refuses_unused_fields_before_any_input() {
    // Given computer use is on with the CUA adapter
    let mut fixture = fixture(json!({"cua_adapter": true}), &[]);
    assert!(fixture.desktop.cua_adapter());
    turn_on(&mut fixture);
    fixture.engine.drain();
    // When a click carries a text field
    let result = fixture
        .desktop
        .run_cua(&json!({"action": "click", "x": 1, "y": 1, "text": "a"}));
    // Then it fails with the invalid-arguments code and nothing reaches the engine
    assert_eq!(result.is_error, Some(true));
    assert_eq!(
        result
            .details
            .as_ref()
            .and_then(|details| details.get("code")),
        Some(&json!(INVALID_ARGUMENTS))
    );
    assert!(fixture.engine.drain().is_empty());
}

#[test]
fn a_batch_stops_at_the_first_failure() {
    // Given an engine whose typing fails
    let mut fixture = fixture(json!({"cua_adapter": true}), &["typeText"]);
    turn_on(&mut fixture);
    fixture.engine.drain();
    // When a batch clicks, types, then moves
    let result = fixture
        .desktop
        .run_cua(&json!({"action": "batch", "actions": [
            {"action": "click", "x": 1, "y": 1},
            {"action": "type", "text": "a"},
            {"action": "move", "x": 2, "y": 2},
        ]}));
    // Then index 1 is reported and the move is never sent
    assert_eq!(result.is_error, Some(true));
    assert_eq!(
        result
            .details
            .as_ref()
            .and_then(|details| details.get("failedIndex")),
        Some(&json!(1))
    );
    let methods = fixture.engine.methods();
    assert!(methods.contains(&"click".to_owned()));
    assert!(!methods.contains(&"moveMouse".to_owned()));
}

#[test]
fn status_lists_the_paths_tried_when_the_engine_is_missing() {
    // Given no engine beside the executable and no engine_path
    let executable_dir = tempfile::tempdir().expect("tempdir");
    let (launcher, _engine) = fake_engine(&[]);
    let mut desktop = NativeDesktop::new(
        ComputerConfig {
            load: Arc::new(|_: &Path| -> Result<Option<Value>, Vec<String>> { Ok(None) }),
            executable_dir: Some(executable_dir.path().to_path_buf()),
            launcher,
            host_supported: true,
        },
        Path::new("/tmp"),
    );
    // When the user runs /computer status
    let reply = desktop.command("status", None);
    // Then the reply says the engine was not found and lists the path tried
    let expected = executable_dir.path().join(engine_file_name());
    assert!(
        matches!(&reply, CommandReply::Warning(text)
            if text.contains("not found") && text.contains(&expected.display().to_string())),
        "{reply:?}"
    );
}

#[test]
fn invalid_settings_name_the_offending_keys() {
    let (launcher, _engine) = fake_engine(&[]);
    let mut desktop = NativeDesktop::new(
        ComputerConfig {
            load: Arc::new(|_: &Path| -> Result<Option<Value>, Vec<String>> {
                Err(vec!["computer.max_width".into()])
            }),
            executable_dir: None,
            launcher,
            host_supported: true,
        },
        Path::new("/tmp"),
    );
    let reply = desktop.command("", None);
    assert!(
        matches!(&reply, CommandReply::Warning(text) if text.contains("computer.max_width")),
        "{reply:?}"
    );
    assert!(
        matches!(desktop.command("sideways", None), CommandReply::Warning(text) if text.contains(USAGE))
    );
}

#[test]
fn shutdown_ends_the_engine() {
    // Given computer use is on
    let mut fixture = fixture(json!({}), &[]);
    turn_on(&mut fixture);
    // When the session shuts down
    fixture.desktop.shutdown();
    // Then the engine has closed its session and exited
    fixture
        .engine
        .exited
        .recv_timeout(WAIT)
        .expect("engine exit");
    assert!(
        fixture
            .engine
            .methods()
            .contains(&"session.close".to_owned())
    );
    assert!(!fixture.desktop.is_on());
}

#[test]
fn settings_defaults_follow_the_spec() {
    let settings = ComputerSettings::from_section(None);
    assert_eq!(settings.display, "all");
    assert_eq!((settings.max_width, settings.max_height), (3840, 2400));
    assert_eq!(settings.screenshot_max_bytes, 5_000_000);
    assert_eq!(settings.stop_hotkey, default_stop_chord());
    assert!(settings.audit_log && settings.screenshot_gc && !settings.cua_adapter);
    let gc_off =
        ComputerSettings::from_section(Some(&json!({"screenshot_gc": {"enabled": false}})));
    assert_eq!(
        session_open_params(&gc_off, None)["screenshotGc"]["staleMs"],
        json!(u64::MAX)
    );
}
