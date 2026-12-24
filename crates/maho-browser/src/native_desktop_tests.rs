use super::*;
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

fn relay_only_status() -> Value {
    json!({
        "suspended": false,
        "globalLive": false,
        "hostRelayLive": true,
        "heartbeatFresh": true,
        "stopPath": "host-relay",
        "reason": "host-relay-not-allowed",
    })
}

fn serve(
    input: impl std::io::Read,
    mut output: impl Write,
    requests: &mpsc::Sender<(String, Value)>,
    suspended: &AtomicBool,
    failing: &[&str],
) {
    let mut held_click = None;
    for line in BufReader::new(input).lines() {
        let Ok(line) = line else { break };
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let method = message["method"].as_str().unwrap_or_default().to_owned();
        let _ = requests.send((method.clone(), message["params"].clone()));
        if method == "fake.chordThenCrash" {
            // The user presses the chord, the engine reports it, then the engine dies.
            suspended.store(true, Ordering::SeqCst);
            let changed =
                json!({"jsonrpc": "2.0", "method": "stopPath.changed", "params": status(true)});
            let _ = writeln!(output, "{changed}").and_then(|()| output.flush());
            break;
        }
        if failing.contains(&format!("chord:{method}").as_str()) {
            // The user presses the chord while this request runs; the engine reports it.
            suspended.store(true, Ordering::SeqCst);
            let changed =
                json!({"jsonrpc": "2.0", "method": "stopPath.changed", "params": status(true)});
            if writeln!(output, "{changed}").is_err() {
                break;
            }
        }
        if failing.contains(&"relay-only")
            && matches!(method.as_str(), "stopPath.start" | "stopPath.status")
        {
            let reply =
                json!({"jsonrpc": "2.0", "id": message["id"], "result": relay_only_status()});
            if writeln!(output, "{reply}")
                .and_then(|()| output.flush())
                .is_err()
            {
                break;
            }
            continue;
        }
        if failing.contains(&"heartbeat-id") && method == "stopPath.heartbeat" {
            let _ = requests.send(("heartbeat-wire".to_owned(), message.clone()));
        }
        let engine_error = |id: &Value, code: &str, message: &str| json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32_000, "message": message, "data": {"code": code}}});
        if method == "$/cancel" {
            // Only a request that is running is given up, like the real engine does.
            if let Some(click) = held_click.take_if(|held| *held == message["params"]["id"]) {
                let cancelled = engine_error(&click, "Cancelled", "cancelled");
                if writeln!(output, "{cancelled}").is_err() {
                    break;
                }
            }
            continue;
        }
        let Some(id) = message.get("id").cloned() else {
            continue;
        };
        if failing.contains(&"hold-click") && method == "click" {
            // Like a long action: it runs until the stop or a cancel interrupts it.
            held_click = Some(id);
            continue;
        }
        if failing.contains(&"busy") && method == "displays" {
            // Like an action that goes on although its request was given up.
            continue;
        }
        if method == "stopPath.stop"
            && let Some(click) = held_click.take()
        {
            let interrupted = engine_error(&click, "Suspended", "input was suspended");
            if writeln!(output, "{interrupted}").is_err() {
                break;
            }
        }
        let reply = if failing.contains(&"relay-only") && method == "click" {
            engine_error(&id, "StopPathUnavailable", "host-relay-not-allowed")
        } else if failing.contains(&method.as_str()) {
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32_002, "message": "input failed"}})
        } else {
            let result = match method.as_str() {
                "engine.hello" => {
                    json!({"protocolVersion": "1", "engineVersion": "test", "buildSha": "", "abi": "senpi-desktop/1"})
                }
                "session.open" => {
                    let capabilities = if failing.contains(&"no-desktop") {
                        json!({"backend": "unavailable", "capture": false, "input": false})
                    } else if failing.contains(&"denied-capture") {
                        json!({"backend": "fake", "capture": false, "input": true, "capturePermission": "denied", "inputPermission": "granted"})
                    } else {
                        json!({"backend": "fake"})
                    };
                    json!({"capabilities": capabilities, "resumeToken": "token-1"})
                }
                "windows" => {
                    let count = if failing.contains(&"full-window-list") {
                        WINDOW_LIST_LIMIT
                    } else {
                        WINDOW_LIST_LIMIT - 1
                    };
                    json!(vec![json!({"id": "w"}); count])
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
            errors: None,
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

pub(crate) struct Fixture {
    pub(crate) desktop: NativeDesktop,
    engine: FakeEngine,
    session_dir: tempfile::TempDir,
    _engine_file: tempfile::TempDir,
}

pub(crate) fn fixture(section: Value, failing: &'static [&'static str]) -> Fixture {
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
    let session_dir = tempfile::tempdir().expect("tempdir");
    Fixture {
        desktop: NativeDesktop::new(
            config,
            session_dir.path().join("computer-use"),
            Path::new("/tmp"),
        ),
        engine,
        session_dir,
        _engine_file: engine_file,
    }
}

/// A fixture's engine, and the folders it uses, apart from its desktop.
pub(crate) struct EngineProbe {
    engine: FakeEngine,
    _dirs: [tempfile::TempDir; 2],
}

impl EngineProbe {
    /// Waits until the engine receives `method`.
    pub(crate) fn wait_for(&self, method: &str) {
        wait_for(&self.engine, method);
    }
}

impl Fixture {
    pub(crate) fn split(self) -> (NativeDesktop, EngineProbe) {
        let probe = EngineProbe {
            engine: self.engine,
            _dirs: [self.session_dir, self._engine_file],
        };
        (self.desktop, probe)
    }
}

pub(crate) fn turn_on(fixture: &mut Fixture) {
    let reply = fixture
        .desktop
        .command("on", Some(fixture.session_dir.path()));
    assert!(matches!(reply, CommandReply::Info(_)), "{reply:?}");
}

/// The fixture's desktop behind a session lock, as the `computer_actions` tool sees it.
struct Shared {
    desktop: Arc<Mutex<NativeDesktop>>,
    engine: FakeEngine,
    _dirs: [tempfile::TempDir; 2],
}

impl Fixture {
    fn share(self) -> Shared {
        Shared {
            desktop: Arc::new(Mutex::new(self.desktop)),
            engine: self.engine,
            _dirs: [self.session_dir, self._engine_file],
        }
    }
}

fn same(desktop: &mut NativeDesktop) -> &mut NativeDesktop {
    desktop
}

type CuaOutcome = Result<ToolResult, ToolError>;

/// Starts a `computer_actions` call on its own thread; the receiver yields its outcome.
fn spawn_cua(shared: &Shared, params: Value, signal: &AbortSignal) -> mpsc::Receiver<CuaOutcome> {
    spawn_cua_warning(shared, params, signal, mpsc::channel().0)
}

/// [`spawn_cua`] that sends what the user is warned of to `warnings`.
fn spawn_cua_warning(
    shared: &Shared,
    params: Value,
    signal: &AbortSignal,
    warnings: mpsc::Sender<String>,
) -> mpsc::Receiver<CuaOutcome> {
    let (sender, outcome) = mpsc::channel();
    let desktop = Arc::clone(&shared.desktop);
    let signal = signal.clone();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime");
        let warnings = Mutex::new(warnings);
        let warn: Warn = Arc::new(move |message: &str| {
            let _ = lock(&warnings).send(message.to_owned());
        });
        let calls = Calls::default();
        let call = run_cua(desktop, same, params, signal, &calls, &warn);
        let _ = sender.send(runtime.block_on(call));
    });
    outcome
}

fn cua(shared: &Shared, params: Value) -> ToolResult {
    spawn_cua(shared, params, &AbortSignal::default())
        .recv_timeout(WAIT)
        .expect("computer_actions settles")
        .expect("computer_actions result")
}

/// Waits until the fake engine receives `method`.
fn wait_for(engine: &FakeEngine, method: &str) {
    loop {
        let (seen, _) = engine
            .requests
            .recv_timeout(WAIT)
            .unwrap_or_else(|_| panic!("the engine never received {method}"));
        if seen == method {
            return;
        }
    }
}

fn failed_index(result: &ToolResult) -> Option<&Value> {
    result
        .details
        .as_ref()
        .and_then(|details| details.get("failedIndex"))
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
    let requests: Vec<(String, Value)> = fixture
        .engine
        .drain()
        .into_iter()
        .filter(|(method, _)| method != "stopPath.heartbeat")
        .collect();
    let methods: Vec<&str> = requests.iter().map(|(method, _)| method.as_str()).collect();
    assert_eq!(methods, ["engine.hello", "session.open", "stopPath.start"]);
    let open = &requests[1].1;
    assert_eq!(open["display"], json!("all"));
    // And oversized screenshots go to the private folder, which exists for this user only
    let artifacts = fixture.session_dir.path().join("computer-use");
    assert_eq!(open["artifactDir"], json!(artifacts));
    assert!(artifacts.is_dir());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&artifacts)
            .expect("private folder")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }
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
    let shared = fixture.share();
    cua(&shared, json!({"action": "click", "x": 1, "y": 1}));
    // Then no resume is ever sent
    assert!(
        !shared
            .engine
            .methods()
            .contains(&"stopPath.resume".to_owned())
    );
    // When the user runs /computer resume
    let reply = lock(&shared.desktop).command("resume", None);
    // Then exactly one resume carries the session's token
    assert!(matches!(reply, CommandReply::Info(_)), "{reply:?}");
    let resumes: Vec<Value> = shared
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
fn a_chord_stop_keeps_the_engine_session_open() {
    // Given computer use is on and the user pressed the stop chord, which mhc has not asked about
    let mut fixture = fixture(json!({}), &[]);
    turn_on(&mut fixture);
    fixture.engine.drain();
    fixture.engine.suspended.store(true, Ordering::SeqCst);
    // When the agent closes the engine session
    let refused = fixture.desktop.run("close", &json!({}));
    // Then the close is refused, the engine session stays open and input stays refused
    assert_eq!(refused.err().as_deref(), Some(CLOSE_WHILE_STOPPED));
    let clicked = fixture.desktop.run("click", &json!({"x": 1, "y": 1}));
    assert_eq!(clicked.err().as_deref(), Some(USER_STOPPED));
    let methods = fixture.engine.methods();
    assert!(
        !methods.contains(&"session.close".to_owned()),
        "{methods:?}"
    );
    assert!(!methods.contains(&"click".to_owned()), "{methods:?}");
    assert_eq!(fixture.engine.launches.load(Ordering::SeqCst), 1);
}

#[test]
fn a_chord_stop_survives_off_and_on() {
    // Given the user pressed the stop chord, which mhc has not asked about, then turned computer
    // use off
    let mut fixture = fixture(json!({}), &[]);
    turn_on(&mut fixture);
    fixture.engine.suspended.store(true, Ordering::SeqCst);
    fixture.desktop.command("off", None);
    // When computer use is turned on again with a fresh engine that knows nothing of the stop
    fixture.engine.suspended.store(false, Ordering::SeqCst);
    turn_on(&mut fixture);
    fixture.engine.drain();
    // Then input is still refused and no click reaches the engine
    let refused = fixture.desktop.run("click", &json!({"x": 1, "y": 1}));
    assert_eq!(refused.err().as_deref(), Some(USER_STOPPED));
    assert!(!fixture.engine.methods().contains(&"click".to_owned()));
}

#[test]
fn a_chord_stop_survives_an_engine_crash() {
    // Given computer use is on and the engine reports a chord stop, then dies
    let mut fixture = fixture(json!({}), &[]);
    turn_on(&mut fixture);
    let crashed = fixture.desktop.engine.as_mut().expect("engine").call(
        "fake.chordThenCrash",
        json!({}),
        WAIT,
    );
    assert!(crashed.is_err());
    fixture
        .engine
        .exited
        .recv_timeout(WAIT)
        .expect("engine exit");
    fixture.engine.drain();
    // When the agent clicks, which starts a fresh engine that knows nothing of the stop
    fixture.engine.suspended.store(false, Ordering::SeqCst);
    let refused = fixture.desktop.run("click", &json!({"x": 1, "y": 1}));
    // Then the click is refused and never sent
    assert_eq!(refused.err().as_deref(), Some(USER_STOPPED));
    assert_eq!(fixture.engine.launches.load(Ordering::SeqCst), 2);
    assert!(!fixture.engine.methods().contains(&"click".to_owned()));
}

#[test]
fn permission_tiers_split_reads_from_input() {
    let tiers_with = |params: Value, native_on: bool| -> Vec<String> {
        computer_permission(&params, native_on)
            .into_iter()
            .flat_map(|request| {
                assert_eq!(request.permission, "computer");
                request.patterns
            })
            .collect()
    };
    let tiers = |params: Value| tiers_with(params, true);
    assert_eq!(tiers(json!({"action": "screenshot"})), ["read"]);
    assert_eq!(tiers(json!({"action": "click"})), ["exec"]);
    assert_eq!(tiers(json!({})), ["exec"]);
    assert!(
        computer_permission(&json!({"action": "click", "backend": "browser"}), true).is_empty()
    );
    // The desktop daemon has the same tiers, named or reached by default, whether or not computer
    // use is on.
    for (action, expected) in [
        ("screenshot", "read"),
        ("status", "read"),
        ("sandbox_list", "read"),
        ("click", "exec"),
        ("type", "exec"),
        ("sandbox_start", "exec"),
        ("sandbox_stop", "exec"),
    ] {
        let named = json!({"action": action, "backend": "desktop"});
        assert_eq!(tiers_with(named.clone(), false), [expected], "{action}");
        assert_eq!(tiers_with(named, true), [expected], "{action}");
        assert_eq!(
            tiers_with(json!({"action": action}), false),
            [expected],
            "{action}"
        );
    }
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
    let shared = fixture.share();
    // When a click carries a text field
    let result = cua(
        &shared,
        json!({"action": "click", "x": 1, "y": 1, "text": "a"}),
    );
    // Then it fails with the invalid-arguments code and nothing reaches the engine
    assert_eq!(result.is_error, Some(true));
    assert_eq!(
        result
            .details
            .as_ref()
            .and_then(|details| details.get("code")),
        Some(&json!(INVALID_ARGUMENTS))
    );
    assert!(
        shared
            .engine
            .methods()
            .into_iter()
            .all(|method| method == "stopPath.heartbeat")
    );
}

#[test]
fn computer_actions_caps_waits_and_batches() {
    // Given the longest wait and the largest batch
    let wait = |ms: u64| json!({"action": "wait", "ms": ms});
    let batch = |steps: usize| json!({"action": "batch", "actions": vec![json!({"action": "move", "x": 1, "y": 1}); steps]});
    // Then they are accepted, and one more is refused before any input
    assert_eq!(validate_cua(&wait(MAX_WAIT_MS), false), Ok(()));
    assert!(validate_cua(&wait(MAX_WAIT_MS + 1), false).is_err());
    assert_eq!(validate_cua(&batch(MAX_BATCH_STEPS), false), Ok(()));
    assert!(validate_cua(&batch(MAX_BATCH_STEPS + 1), false).is_err());
}

#[test]
fn an_aborted_batch_sends_no_more_input() {
    // Given a batch that clicks, waits as long as allowed, then moves
    let mut fixture = fixture(json!({"cua_adapter": true}), &[]);
    turn_on(&mut fixture);
    fixture.engine.drain();
    let shared = fixture.share();
    let signal = AbortSignal::default();
    let outcome = spawn_cua(
        &shared,
        json!({"action": "batch", "actions": [
            {"action": "click", "x": 1, "y": 1},
            {"action": "wait", "ms": MAX_WAIT_MS},
            {"action": "move", "x": 2, "y": 2},
        ]}),
        &signal,
    );
    wait_for(&shared.engine, "click");
    // When the call is aborted
    signal.abort();
    // Then it ends as aborted without waiting out the pause, and the move is never sent
    let outcome = outcome.recv_timeout(WAIT).expect("the batch ends");
    assert!(matches!(outcome, Err(ToolError::Aborted)), "{outcome:?}");
    assert!(!shared.engine.methods().contains(&"moveMouse".to_owned()));
}

#[test]
fn an_abort_ends_the_step_that_is_running() {
    // Given a batch whose click runs until the engine is told to give it up
    for (failing, confirmed) in [
        (&["hold-click"] as &'static [&'static str], true),
        (&["hold-click", "busy"], false),
    ] {
        let mut fixture = fixture(json!({"cua_adapter": true}), failing);
        turn_on(&mut fixture);
        if !confirmed {
            // The engine never confirms, so there is nothing to wait for.
            fixture.desktop.stop_timeout = Duration::ZERO;
        }
        let shared = fixture.share();
        let signal = AbortSignal::default();
        let (warnings, warned) = mpsc::channel();
        let outcome = spawn_cua_warning(
            &shared,
            json!({"action": "batch", "actions": [
                {"action": "click", "x": 1, "y": 1},
                {"action": "move", "x": 2, "y": 2},
            ]}),
            &signal,
            warnings,
        );
        wait_for(&shared.engine, "click");
        // When the call is aborted
        signal.abort();
        // Then the engine gives the click up, and nothing follows it
        let outcome = outcome.recv_timeout(WAIT).expect("the batch ends");
        wait_for(&shared.engine, "$/cancel");
        assert!(!shared.engine.methods().contains(&"moveMouse".to_owned()));
        // And the user hears of it only when the engine did not confirm that the click ended
        let warned: Vec<String> = warned.iter().collect();
        if confirmed {
            assert!(matches!(outcome, Err(ToolError::Aborted)), "{outcome:?}");
            assert_eq!(warned, Vec::<String>::new());
        } else {
            assert!(
                matches!(&outcome, Err(ToolError::Message(text)) if text == STOP_UNCONFIRMED),
                "{outcome:?}"
            );
            assert_eq!(warned, [STOP_UNCONFIRMED]);
        }
    }
}

#[test]
fn a_waiting_batch_leaves_computer_stop_usable() {
    // Given a batch that clicks, waits as long as allowed, then moves
    let mut fixture = fixture(json!({"cua_adapter": true}), &[]);
    turn_on(&mut fixture);
    fixture.engine.drain();
    let shared = fixture.share();
    let signal = AbortSignal::default();
    let outcome = spawn_cua(
        &shared,
        json!({"action": "batch", "actions": [
            {"action": "click", "x": 1, "y": 1},
            {"action": "wait", "ms": MAX_WAIT_MS},
            {"action": "move", "x": 2, "y": 2},
        ]}),
        &signal,
    );
    wait_for(&shared.engine, "click");
    // When the user runs /computer stop while the batch is running
    let (sender, replies) = mpsc::channel();
    let desktop = Arc::clone(&shared.desktop);
    std::thread::spawn(move || {
        let _ = sender.send(lock(&desktop).command("stop", None));
    });
    // Then the command answers without waiting for the batch
    let reply = replies
        .recv_timeout(WAIT)
        .expect("/computer stop answers during the wait");
    assert!(matches!(reply, CommandReply::Info(_)), "{reply:?}");
    // And the batch ends without sending the move (at the next step, or on abort while waiting)
    signal.abort();
    let outcome = outcome.recv_timeout(WAIT).expect("the batch ends");
    match &outcome {
        Err(ToolError::Aborted) => {}
        Ok(result) => assert_eq!(failed_index(result), Some(&json!(1)), "{result:?}"),
        Err(error) => panic!("unexpected error: {error}"),
    }
    assert!(!shared.engine.methods().contains(&"moveMouse".to_owned()));
}

#[test]
fn a_stop_during_a_batch_ends_it_before_the_next_step() {
    // Given an engine on which the user presses the stop chord while a click runs
    let mut fixture = fixture(json!({"cua_adapter": true}), &["chord:click"]);
    turn_on(&mut fixture);
    fixture.engine.drain();
    let shared = fixture.share();
    // When a batch clicks and then takes a screenshot
    let result = cua(
        &shared,
        json!({"action": "batch", "actions": [
            {"action": "click", "x": 1, "y": 1},
            {"action": "screenshot"},
        ]}),
    );
    // Then the batch fails at index 1 with the user-stopped error and captures nothing
    assert_eq!(result.is_error, Some(true));
    assert_eq!(failed_index(&result), Some(&json!(1)));
    assert!(
        matches!(result.content.first(), Some(ToolContent::Text { text, .. }) if text.contains(USER_STOPPED)),
        "{result:?}"
    );
    assert!(!shared.engine.methods().contains(&"capture".to_owned()));
}

#[test]
fn a_batch_stops_at_the_first_failure() {
    // Given an engine whose typing fails
    let mut fixture = fixture(json!({"cua_adapter": true}), &["typeText"]);
    turn_on(&mut fixture);
    fixture.engine.drain();
    let shared = fixture.share();
    // When a batch clicks, types, then moves
    let result = cua(
        &shared,
        json!({"action": "batch", "actions": [
            {"action": "click", "x": 1, "y": 1},
            {"action": "type", "text": "a"},
            {"action": "move", "x": 2, "y": 2},
        ]}),
    );
    // Then index 1 is reported and the move is never sent
    assert_eq!(result.is_error, Some(true));
    assert_eq!(failed_index(&result), Some(&json!(1)));
    let methods = shared.engine.methods();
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
        executable_dir.path().join("computer-use"),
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
        PathBuf::from("/nonexistent/computer-use"),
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
        session_open_params(&gc_off, Path::new("/private"), None)["screenshotGc"]["staleMs"],
        json!(u64::MAX)
    );
}

#[test]
fn heartbeat_sends_request_ids_and_delivers_stop_changes_while_idle() {
    let (launcher, engine) = fake_engine(&["heartbeat-id", "chord:stopPath.heartbeat"]);
    let io = launcher(Path::new("fake")).expect("fake engine");
    let mut client = EngineClient::attach(io);
    client.start_heartbeat_every(Duration::from_millis(10));
    let wire = loop {
        let (method, payload) = engine
            .requests
            .recv_timeout(WAIT)
            .expect("heartbeat wire frame");
        if method == "heartbeat-wire" {
            break payload;
        }
    };
    assert_eq!(wire["method"], json!("stopPath.heartbeat"));
    assert!(wire["id"].is_u64(), "{wire}");
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        if client
            .stop_status()
            .is_some_and(|status| is_suspended(&status))
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "stopPath.changed never arrived"
        );
        std::thread::yield_now();
    }
    client.shutdown();
    engine.exited.recv_timeout(WAIT).expect("engine exit");
}

#[test]
fn turning_on_and_status_surface_degraded_stop_paths() {
    let mut fixture = fixture(json!({}), &["relay-only"]);
    let on = fixture
        .desktop
        .command("on", Some(fixture.session_dir.path()));
    assert!(
        matches!(&on, CommandReply::Warning(text)
            if text.contains("host-relay") && text.contains("host-relay-not-allowed")),
        "{on:?}"
    );
    // Only Linux desktops lack a global stop key by design, so only there is the setting named.
    const SETTING: &str = "computer.allow_host_relay_only_stop";
    assert_eq!(
        on.text().contains(SETTING),
        cfg!(target_os = "linux"),
        "{on:?}"
    );
    let refused = fixture
        .desktop
        .run("click", &json!({"x": 1, "y": 1}))
        .expect_err("input is blocked");
    assert!(refused.contains("host-relay-not-allowed"), "{refused}");
    assert_eq!(
        refused.contains(SETTING),
        cfg!(target_os = "linux"),
        "{refused}"
    );
    for reason in ["host-relay-not-allowed", "no-global-listener"] {
        assert!(relay_only_advice(reason, true).is_some_and(|advice| advice.contains(SETTING)));
        assert_eq!(relay_only_advice(reason, false), None);
    }
    assert_eq!(relay_only_advice("heartbeat-stale", true), None);
    let status = fixture.desktop.command("status", None);
    assert!(
        status
            .text()
            .contains("Stop path: host-relay (host-relay-not-allowed)"),
        "{status:?}"
    );
}

#[test]
fn computer_stop_interrupts_the_running_action() {
    // Given an action that runs until the engine is stopped, and holds the session meanwhile
    let mut fixture = fixture(json!({}), &["hold-click"]);
    turn_on(&mut fixture);
    fixture.engine.drain();
    let shared = fixture.share();
    let stop = lock(&shared.desktop).stop_handle();
    let (clicked, outcome) = mpsc::channel();
    let desktop = Arc::clone(&shared.desktop);
    std::thread::spawn(move || {
        let _ = clicked.send(lock(&desktop).run("click", &json!({"x": 1, "y": 1})));
    });
    wait_for(&shared.engine, "click");
    // When the user runs /computer stop
    let (replied, replies) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = replied.send(stop.stop());
    });
    // Then the stop answers and the action ends as stopped by the user
    let reply = replies.recv_timeout(WAIT).expect("the stop answers");
    assert!(matches!(reply, CommandReply::Info(_)), "{reply:?}");
    let outcome = outcome.recv_timeout(WAIT).expect("the action ends");
    assert_eq!(outcome.err().as_deref(), Some(USER_STOPPED));
    // And later input is refused without reaching the engine
    shared.engine.drain();
    let refused = lock(&shared.desktop).run("click", &json!({"x": 1, "y": 1}));
    assert_eq!(refused.err().as_deref(), Some(USER_STOPPED));
    assert!(!shared.engine.methods().contains(&"click".to_owned()));
}

#[test]
fn a_stop_the_engine_does_not_confirm_still_blocks_new_input() {
    // Given an engine that fails to stop
    let mut fixture = fixture(json!({}), &["stopPath.stop"]);
    turn_on(&mut fixture);
    fixture.engine.drain();
    // When the user runs /computer stop
    let reply = fixture.desktop.command("stop", None);
    // Then the user is warned, and no new input is sent
    assert!(matches!(reply, CommandReply::Warning(_)), "{reply:?}");
    let refused = fixture.desktop.run("click", &json!({"x": 1, "y": 1}));
    assert_eq!(refused.err().as_deref(), Some(USER_STOPPED));
    assert!(!fixture.engine.methods().contains(&"click".to_owned()));
}

/// The parameters of the first `method` request the engine received since the last drain.
fn request_params(fixture: &Fixture, method: &str) -> Value {
    fixture
        .engine
        .drain()
        .into_iter()
        .find(|(name, _)| name == method)
        .map(|(_, params)| params)
        .unwrap_or_else(|| panic!("the engine never received {method}"))
}

#[test]
fn ax_element_at_names_the_latest_screenshot() {
    let mut fixture = fixture(json!({}), &[]);
    turn_on(&mut fixture);
    let point = json!({"x": 200, "y": 100});
    // Given no screenshot, the point carries no frame
    fixture
        .desktop
        .run("ax_element_at", &point)
        .expect("element");
    assert_eq!(
        request_params(&fixture, "ax.elementAt"),
        json!({"target": "desktop", "x": 200.0, "y": 100.0})
    );
    // After a screenshot, it is a pixel of that frame
    fixture
        .desktop
        .run("screenshot", &json!({}))
        .expect("screenshot");
    fixture
        .desktop
        .run("ax_element_at", &point)
        .expect("element");
    assert_eq!(
        request_params(&fixture, "ax.elementAt")["frameId"],
        json!("frame-1")
    );
}

#[test]
fn delivery_reaches_every_input_request() {
    let mut fixture = fixture(json!({}), &[]);
    turn_on(&mut fixture);
    for (action, method, mut params) in [
        ("click", "click", json!({"x": 1, "y": 1})),
        ("double_click", "click", json!({"x": 1, "y": 1})),
        ("move", "moveMouse", json!({"x": 1, "y": 1})),
        (
            "drag",
            "drag",
            json!({"path": [{"x": 1, "y": 1}, {"x": 2, "y": 2}]}),
        ),
        ("scroll", "scroll", json!({"x": 1, "y": 1, "dy": 3})),
        ("type", "typeText", json!({"text": "a"})),
        ("key", "keyChord", json!({"keys": "ctrl+s"})),
        ("ax_click", "ax.click", json!({"ref": "e1"})),
    ] {
        fixture.engine.drain();
        // Without the parameter the engine keeps its default
        fixture.desktop.run(action, &params).expect(action);
        let sent = request_params(&fixture, method);
        assert_eq!(sent["opts"].get("deliveryMode"), None, "{action}");
        // With it the request carries the mode
        params["delivery"] = json!("foreground");
        fixture.desktop.run(action, &params).expect(action);
        let sent = request_params(&fixture, method);
        assert_eq!(
            sent["opts"]["deliveryMode"],
            json!("foreground"),
            "{action}"
        );
        // And an unknown mode is refused before anything is sent
        params["delivery"] = json!("sideways");
        let refused = fixture.desktop.run(action, &params).expect_err(action);
        assert!(refused.contains("`delivery`"), "{refused}");
        assert!(!fixture.engine.methods().contains(&method.to_owned()));
    }
}

#[test]
fn the_wait_for_typing_grows_with_the_text() {
    let typing = |chars: usize| json!({"text": "\u{D55C}".repeat(chars)});
    assert_eq!(request_timeout("type", &typing(0)), Ok(REQUEST_TIMEOUT));
    // Characters, not bytes: 60 s and 25 ms for each
    assert_eq!(
        request_timeout("type", &typing(5_000)),
        Ok(Duration::from_secs(185))
    );
    assert_eq!(
        request_timeout("type", &typing(9_600)),
        Ok(MAX_REQUEST_TIMEOUT)
    );
    let refused = request_timeout("type", &typing(9_601)).expect_err("too long");
    assert!(refused.contains("clipboard_write"), "{refused}");
    // An explicit timeout stays the limit, and other actions keep the default
    let mut explicit = typing(9_601);
    explicit["timeout"] = json!(90);
    assert_eq!(
        request_timeout("type", &explicit),
        Ok(Duration::from_secs(90))
    );
    assert_eq!(
        request_timeout("clipboard_write", &typing(9_601)),
        Ok(REQUEST_TIMEOUT)
    );
}

#[test]
fn turning_on_gives_the_reason_when_the_engine_has_no_desktop() {
    // Given an engine whose backend did not start
    let mut fixture = fixture(json!({}), &["no-desktop", "displays"]);
    // When the user runs /computer on
    let reply = fixture.desktop.command("on", None);
    // Then the engine's own error is the reason, and computer use stays on
    assert!(
        matches!(&reply, CommandReply::Warning(text)
            if text.contains("cannot control this desktop: input failed")),
        "{reply:?}"
    );
    assert!(fixture.desktop.is_on());
}

#[test]
fn turning_on_lists_denied_permissions() {
    let mut fixture = fixture(json!({}), &["denied-capture"]);
    let reply = fixture.desktop.command("on", None);
    assert!(
        matches!(&reply, CommandReply::Warning(text)
            if text.contains("Permissions denied: screen capture.")),
        "{reply:?}"
    );
}

#[test]
fn a_full_window_list_says_that_it_is_cut() {
    let cases: [(&'static [&'static str], bool); 2] = [(&["full-window-list"], true), (&[], false)];
    for (flags, cut) in cases {
        let mut fixture = fixture(json!({}), flags);
        turn_on(&mut fixture);
        let listed = fixture.desktop.run("windows", &json!({})).expect("windows");
        assert_eq!(
            listed.text.contains("only the first 48 windows"),
            cut,
            "{flags:?}"
        );
    }
}

#[test]
fn an_engine_that_exits_is_quoted() {
    // Given a program that rejects `--stdio` on its standard error and exits: this test binary
    let engine = std::env::current_exe().expect("test binary");
    let dir = tempfile::tempdir().expect("tempdir");
    let mut desktop = NativeDesktop::new(
        ComputerConfig {
            load: Arc::new(move |_: &Path| -> Result<Option<Value>, Vec<String>> {
                Ok(Some(json!({"engine_path": engine})))
            }),
            executable_dir: None,
            launcher: Arc::new(spawn_engine),
            host_supported: true,
        },
        dir.path().join("computer-use"),
        dir.path(),
    );
    // When the user turns computer use on
    let reply = desktop.command("on", None);
    // Then the reply quotes the program, and so does the status
    assert!(
        matches!(&reply, CommandReply::Warning(text) if text.contains("stdio")),
        "{reply:?}"
    );
    let status = desktop.command("status", None);
    assert!(status.text().contains("last exit: code "), "{status:?}");
    assert!(status.text().contains("stdio"), "{status:?}");
}

#[test]
fn only_the_end_of_a_long_error_log_is_kept() {
    // Given more output than is kept, cut inside a character
    let written = format!("{}the end", "\u{D55C}".repeat(ERROR_LOG_BYTES));
    let client = EngineClient::attach(EngineIo {
        input: Box::new(std::io::sink()),
        output: Box::new(std::io::empty()),
        errors: Some(Box::new(std::io::Cursor::new(written))),
        child: None,
    });
    // When a request finds the engine gone
    let error = client
        .call("displays", json!({}), WAIT)
        .expect_err("the engine is gone");
    // Then the message ends with the last of it, in whole characters
    assert!(error.message.ends_with("the end"), "{}", error.message);
    assert!(error.message.len() < ERROR_LOG_BYTES + 100);
    assert!(!error.message.contains(char::REPLACEMENT_CHARACTER));
}
